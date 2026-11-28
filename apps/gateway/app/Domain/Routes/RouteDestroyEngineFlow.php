<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\EngineWait;
use App\Domain\Engine\StepSpec;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use LogicException;
use RuntimeException;

/**
 * `route:destroy` on the state machine (ADR 0271; docs/cli/route/engine/destroy.mmd), composed of host primitives. It reads the
 * withdrawal plan the Gateway admitted (`route_lifecycle.plan`, NativeRouteRemovalSteps) and the digests of the files it was
 * rendered from (`route_guards`):
 *
 * - `dnsread-<i>-records`, `dnsread-<i>-catalog`: `file.read` of each VPN Node's dnsmasq records and private DNS catalog;
 * - `dnsunlink-<i>-records`, `dnsunlink-<i>-catalog`: `file.ensure` absent of a link a read found in a file's place, only then;
 * - `dns-<i>`: `config.apply` of both files under the DNS lock, guarded by the digests the Gateway rendered from at admission;
 *   dnsmasq tests them and both DNS services restart;
 * - `grace`: the Gateway waits 31 s from the last DNS receipt, so resolvers that honour the TTL stop asking first ([EngineWait]);
 * - `caddyread-<node>`: `file.read` of the Caddyfile on each Node that served the Route;
 * - `guard-<node>`: the Gateway refuses a Caddyfile that holds neither the render it captured at admission nor the desired one;
 * - `caddyunlink-<node>`: `file.ensure` absent of a link in the Caddyfile's place, only then;
 * - `withdraw-<node>`: `config.apply` of the Caddyfile under the Node's publication lock, validated and reloaded;
 * - `poll-<node>`: `http.probe` of Caddy's admin API until no withdrawn name is in its live configuration;
 * - `sibling-<node>`: a TLS handshake with another Route on that Node, so Caddy still serves the rest.
 *
 * Each read's receipt is the step's output, so a retry sends the same guard. `--offline`,
 * a replacement, LAN rules, the Ingress edge, any URL write, a production placement, access rows, and leaf folders or pools (the
 * account's home and group come from `account.read`, agent 0.37.0) start on Swamp ([EngineUnsupported]). Each step maps onto the
 * Swamp chart step it is part of, so the projection records the same `failed_step` and that step's error code.
 */
final readonly class RouteDestroyEngineFlow implements EngineDefinition, EngineSkip, EngineWait
{
    public const string Kind = 'route.destroy';

    /** The input a VPN Node must take for instance.destroy's Route steps: per-file digests of what the Gateway rendered from. */
    public const string GuardedDns = 'dns.guarded_records';

    /** The executor's code for a pool that failed its test or reload, which the Swamp chart's pool step reports. */
    public const string PoolFailed = 'route.pool_failed';

    /** The DNS grace: the records' TTL of 30 s and one more second. */
    public const int GraceMs = 31_000;

    /** The files, locks and services of a Node's publication: they arrive in every order, never in the executor. */
    public const string Caddyfile = '/etc/caddy/Caddyfile';

    public const string CaddyLock = '/etc/caddy/.orbit-publish.lock';

    public const string Certificates = '/etc/caddy/orbit-certificates';

    public const string Records = '/etc/dnsmasq.d/orbit-records.conf';

    public const string Catalog = '/var/lib/orbit/private-dns/catalog.json';

    public const string DnsLock = '/run/lock/orbit-dnsmasq.lock';

    /** The executor's recovery records: one stable folder per Operation and step, outside every managed path. */
    public const string Recovery = '/var/lib/orbit/executor/recovery';

    /** Caddy's admin endpoint on the Node, read back after the reload, for about 5 s at most (ORB-6335). */
    public const string Admin = 'http://127.0.0.1:2019/config/';

    public const int AdminBudgetMs = 5_000;

    /** Each step prefix's Swamp chart label (NativeRouteRemovalProjection::StepCodes): a read and a check belong to their write. */
    private const array Labels = ['dns' => 'Remove private DNS', 'dnsread' => 'Remove private DNS', 'dnsunlink' => 'Remove private DNS',
        'grace' => 'Wait the DNS grace', 'caddyread' => 'Withdraw site, remove cert', 'guard' => 'Withdraw site, remove cert',
        'caddyunlink' => 'Withdraw site, remove cert', 'withdraw' => 'Withdraw site, remove cert', 'account' => 'Withdraw site, remove cert',
        'identity' => 'Withdraw site, remove cert', 'caddyback' => 'Converge PHP-FPM pools',
        'poolread' => 'Withdraw site, remove cert', 'leaf' => 'Withdraw site, remove cert', 'leafhome' => 'Withdraw site, remove cert',
        'pools' => 'Converge PHP-FPM pools',
        'poll' => 'Withdraw site, remove cert', 'sibling' => 'Check nothing is left'];

    public function __construct(private NativeRouteRemovalProjection $projection, private RouteEngineFlow $create,
        private DevelopmentSiteRepository $sites) {}

    public function steps(Operation $operation): array
    {
        $plan = self::plan($operation);
        self::domains($operation);
        // A public Route, or a Process proxy behind the Ingress, has a placement this flow does not withdraw (captured at admission).
        if (($operation->input['route_private_development'] ?? false) !== true) {
            throw new EngineUnsupported('Only a private development Route\'s removal runs on the engine.');
        }
        if (($operation->input['offline'] ?? false) !== false || ($plan['offline'] ?? false) !== false) {
            throw new EngineUnsupported('route.destroy --offline runs on Swamp.');
        }
        if (isset($operation->input['production_control'])) {
            throw new EngineUnsupported('A production release runs on Swamp.');
        }
        foreach (RouteExecutionProof::objects(ValidatedData::object($operation->input['route_removal'] ?? [])['nodes'] ?? []) as $member) {
            if (($member['production_instance_ids'] ?? []) !== []) {
                throw new EngineUnsupported('A Route of a production Instance runs on Swamp.');
            }
        }
        foreach (['lan_remove', 'ingress_close', 'lan_absent'] as $list) {
            if (($plan[$list] ?? []) !== []) {
                throw new EngineUnsupported("route.destroy with {$list} runs on Swamp.");
            }
        }
        $retire = ValidatedData::object($plan['retire']);
        foreach (['url_lines', 'env_files', 'lan', 'acl', 'links'] as $list) {
            if (($retire[$list] ?? []) !== []) {
                throw new EngineUnsupported("route.destroy with {$list} runs on Swamp.");
            }
        }
        $pools = ValidatedData::object($plan['pools']);
        if (array_diff(ValidatedData::integerList($pools['site_nodes'] ?? []), ValidatedData::integerList($plan['retire_nodes'])) !== []) {
            throw new EngineUnsupported('A pool change on a Node the Route does not leave runs on Swamp.');
        }
        // A Node can appear twice: once for its sites, once for its leaves.
        $nodes = array_values(array_unique(ValidatedData::integerList($plan['retire_nodes'])));
        if ($nodes === []) {
            throw new EngineUnsupported('A removal without a serving Node runs on Swamp.');
        }
        $vpns = array_map(static fn (array $row): int => ValidatedData::integer($row['node_id']), RouteExecutionProof::objects($plan['dns']));
        self::development($nodes, $vpns);
        // The hold the bind takes (holdNodes) covers every Node the flow reads or writes, the DNS-only VPN Nodes too.
        if (array_diff([...$nodes, ...$vpns], RouteWriteNodes::of($operation->input ?? [])) !== []) {
            throw new EngineUnsupported('A Node outside the Route write\'s Nodes runs on Swamp.');
        }
        $steps = $dns = $identities = [];
        // The accounts are read, and an absent or unreadable one refuses, before any step changes a file.
        foreach ($nodes as $node) {
            if (self::pools($operation, $node) !== [] || self::leaves($operation, $node) !== []) {
                $steps[] = new StepSpec("account-{$node}", $node, 'account.read', (string) $node, budgetMs: 60_000, resendMs: 10_000);
                $steps[] = new StepSpec($identities[] = "identity-{$node}", 0, 'route.guard', 'gateway', ["account-{$node}"], budgetMs: 30_000);
            }
        }
        foreach ($vpns as $index => $vpn) {
            self::digest(self::guard($operation, $vpn), 'records');
            self::digest(self::guard($operation, $vpn), 'catalog_file');
            RouteEngineFlow::fits(self::dnsInput($operation, $index, null));
            $built = self::dnsSteps($index, $vpn, [], $identities, false);
            $steps = [...$steps, ...$built];
            $dns[] = "dns-{$index}";
        }
        $after = $identities;
        if ($dns !== []) {
            $steps[] = new StepSpec('grace', 0, 'route.dns_grace', 'gateway', $dns, budgetMs: 60_000);
            $after = ['grace'];
        }
        foreach ($nodes as $node) {
            self::poolsKept($operation, $node);
            self::digest(self::guard($operation, $node), 'caddy');
            // Every order must sign within the limit before anything starts.
            RouteEngineFlow::fits(self::withdrawInput($operation, $node, null));
            $pools = self::pools($operation, $node);
            $leaves = self::leaves($operation, $node);
            $reads = ["caddyread-{$node}"];
            $steps[] = new StepSpec("caddyread-{$node}", $node, 'file.read', (string) $node, $after, budgetMs: 60_000, resendMs: 10_000);
            if (in_array("identity-{$node}", $identities, true)) {
                $reads[] = "identity-{$node}";
            }
            foreach (array_keys($pools) as $index) {
                $steps[] = new StepSpec($reads[] = "poolread-{$node}-{$index}", $node, 'file.read', (string) $node, $after, budgetMs: 60_000, resendMs: 10_000);
            }
            $steps[] = new StepSpec("guard-{$node}", 0, 'route.guard', 'gateway', $reads, budgetMs: 30_000);
            $steps[] = new StepSpec("caddyunlink-{$node}", $node, 'file.ensure', (string) $node, ["guard-{$node}"], budgetMs: 60_000, resendMs: 10_000);
            $steps[] = new StepSpec("withdraw-{$node}", $node, 'config.apply', (string) $node, ["caddyunlink-{$node}"], budgetMs: 600_000, resendMs: 30_000);
            $steps[] = new StepSpec($last = "poll-{$node}", $node, 'http.probe', (string) $node, ["withdraw-{$node}"], budgetMs: 60_000, resendMs: 10_000);
            // The pools converge once Caddy no longer routes to the scope, as the Swamp chart's pool step follows its withdrawal. A
            // pool that fails its write, test or reload is put back by config.apply, and the Caddyfile the Gateway captured at
            // admission goes back too, so the Route keeps serving as on main (`caddyback`, only after that failure).
            if ($pools !== []) {
                self::poolForms($operation, $node);
                $steps[] = new StepSpec("pools-{$node}", $node, 'config.apply', (string) $node, [$last], budgetMs: 600_000, resendMs: 30_000);
                $last = "pools-{$node}";
                $steps[] = new StepSpec("caddyback-{$node}", $node, 'config.apply', (string) $node, ["withdraw-{$node}"], budgetMs: 600_000, resendMs: 30_000, onFailure: true);
            }
            // The leaves go only once the Caddy that served them no longer names them.
            $done = [];
            foreach (array_keys($leaves) as $index) {
                foreach (['leaf', 'leafhome'] as $copy) {
                    $steps[] = new StepSpec($done[] = "{$copy}-{$node}-{$index}", $node, 'file.ensure', (string) $node, [$last], budgetMs: 60_000, resendMs: 10_000);
                }
            }
            $steps[] = new StepSpec("sibling-{$node}", 0, 'route.probe', 'gateway', $done === [] ? [$last] : $done, budgetMs: 60_000);
        }

        return $steps;
    }

    /**
     * The steps that move one VPN Node's private DNS records and catalog with host primitives, shared by every engine Route write
     * that moves private DNS (route.destroy; route.update; the clone withdrawal of instance.destroy reuses it):
     *
     * - `dnsread-<i>-records`, `dnsread-<i>-catalog`: `file.read` of each file, after `$after`;
     * - `dnsguard-<i>` (with `$guard`): a Gateway step after both reads that checks both files before either changes; the flow
     *   answers it from [self::dnsGuard];
     * - `dnsunlink-<i>-<file>`: `file.ensure` absent of a link a read found in the file's place, only then ([self::dnsNeeded]),
     *   after its read (or the guard) and `$unlinkAfter`;
     * - `dns-<i>`: one `config.apply` of both files under the DNS lock ([self::guardedDns]).
     *
     * Each step's input comes from [self::dnsStepInput] and the flow's own [self::guardedDns] call for `dns-<i>`.
     *
     * @param  list<string>  $after
     * @param  list<string>  $unlinkAfter
     * @return list<StepSpec> The last step is the `config.apply`.
     */
    public static function dnsSteps(int $index, int $vpn, array $after, array $unlinkAfter, bool $guard): array
    {
        $read = static fn (string $file): StepSpec => new StepSpec("dnsread-{$index}-{$file}", $vpn, 'file.read', (string) $vpn, $after, budgetMs: 60_000, resendMs: 10_000);
        $unlink = static fn (string $file, string $after) => new StepSpec("dnsunlink-{$index}-{$file}", $vpn, 'file.ensure', (string) $vpn, [$after, ...$unlinkAfter],
            budgetMs: 60_000, resendMs: 10_000);
        $unlinks = ["dnsunlink-{$index}-records", "dnsunlink-{$index}-catalog"];
        // Without a guard each link removal follows its own read (route.destroy's order); with one, both follow the guard.
        $steps = $guard ? [$read('records'), $read('catalog'),
            new StepSpec("dnsguard-{$index}", 0, 'route.guard', 'gateway', ["dnsread-{$index}-records", "dnsread-{$index}-catalog"], budgetMs: 30_000),
            $unlink('records', "dnsguard-{$index}"), $unlink('catalog', "dnsguard-{$index}")]
            : [$read('records'), $unlink('records', "dnsread-{$index}-records"), $read('catalog'), $unlink('catalog', "dnsread-{$index}-catalog")];
        $steps[] = new StepSpec("dns-{$index}", $vpn, 'config.apply', (string) $vpn, $unlinks, budgetMs: 120_000, resendMs: 20_000);

        return $steps;
    }

    /**
     * The input of a [self::dnsSteps] read or link removal: the file's path, or its link's removal. The removal refuses
     * `owned_revision_conflict` for anything but a link in the file's place.
     *
     * @return array<string, mixed>
     */
    public static function dnsStepInput(string $step, EngineRun $run): array
    {
        $parts = explode('-', $step);

        return str_starts_with($step, 'dnsread-') ? ['path' => $parts[2] === 'records' ? self::Records : self::Catalog] : self::unlink($step, $run);
    }

    /**
     * The `dnsguard-<i>` step of [self::dnsSteps], after both reads and before either file changes: each file is a link (removed
     * next, never followed) or a plain file that [self::guardedDns] admits, the admitted state as rendered or in Swamp's or the
     * canonical serialization, or the desired state as rendered or in Swamp's serialization. Anything else, a changed answer or
     * another kind at either path, refuses `owned_revision_conflict`, so a conflict on either file leaves both as they were.
     *
     * @param  array<string, mixed>  $row  The rendered records and catalog.
     * @param  array<string, mixed>  $guard
     */
    public static function dnsGuard(int $operationId, int $index, array $row, array $guard, EngineRun $run): string
    {
        $reads = ['records' => self::read($run, "dnsread-{$index}-records"), 'catalog' => self::read($run, "dnsread-{$index}-catalog")];
        $files = array_column(RouteExecutionProof::objects(self::guardedDns($operationId, "dns-{$index}", $row, $guard, $reads['records'], $reads['catalog'])['files']),
            'from_sha256', 'path');
        foreach ([self::Records => 'records', self::Catalog => 'catalog'] as $path => $file) {
            if ($reads[$file]['kind'] !== 'link' && ($reads[$file]['kind'] !== 'file' || $files[$path] !== $reads[$file]['sha256'])) {
                throw new EngineStepRefusal('owned_revision_conflict', "The {$file} file on VPN Node ".ValidatedData::integer($row['node_id']).' changed outside this Route.');
            }
        }

        return 'both DNS files hold what the write was admitted against';
    }

    /** Whether a [self::dnsSteps] link removal runs: only when its read found something other than a plain file or nothing. */
    public static function dnsNeeded(string $step, EngineRun $run): bool
    {
        return ! in_array(self::read($run, self::readOf($step))['kind'], ['absent', 'file'], true);
    }

    /**
     * Refuses the start, in its bind transaction, while another open Route write on either engine writes or holds a Node this
     * removal reads or writes (RouteWriteNodes): the serving Nodes and the VPN Nodes. The engine rewrites their whole files.
     */
    public static function holdNodes(Operation $operation): void
    {
        if ($operation->kind === self::Kind) {
            RouteWriteNodes::refuseEngineBeside($operation, RouteWriteNodes::of($operation->input ?? []));
        }
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $parts = explode('-', $step);
        $index = (int) ($parts[1] ?? 0);

        return match ($parts[0]) {
            'dnsread' => self::dnsStepInput($step, $run),
            'dns' => self::dnsInput($operation, $index, $run),
            'caddyread' => ['path' => self::Caddyfile],
            'dnsunlink' => self::dnsStepInput($step, $run),
            'caddyunlink' => self::unlink($step, $run),
            'account' => ['user' => self::account($operation, $index)],
            'poolread' => ['path' => self::pools($operation, $index)[(int) $parts[2]]['path']],
            'pools' => self::poolsInput($operation, $index, $run),
            'caddyback' => self::caddyBack($operation, $index),
            'leaf', 'leafhome' => self::leafInput($operation, $index, (int) $parts[2], $parts[0] === 'leafhome', $run),
            'withdraw' => self::withdrawInput($operation, $index, $run),
            'poll' => ['url' => self::Admin, 'budget_ms' => self::AdminBudgetMs,
                'lacks' => array_map(static fn (string $domain): string => '"'.$domain.'"', self::domains($operation))],
            default => throw new LogicException("Step [{$step}] is a Gateway step."),
        };
    }

    /** A removal of a link runs only when the read found a link in the file's place (or another kind, which its input refuses). */
    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        $kind = explode('-', $step, 2)[0];

        if ($kind === 'caddyback') {
            return ($run->steps['pools-'.explode('-', $step)[1]] ?? null)?->status === 'failed';
        }
        if ($kind === 'pools') {
            return self::poolsInput($operation, (int) explode('-', $step)[1], $run)['files'] !== [];
        }

        return match ($kind) {
            'dnsunlink' => self::dnsNeeded($step, $run),
            'caddyunlink' => ! in_array(self::read($run, self::readOf($step))['kind'], ['absent', 'file'], true),
            default => true,
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        [$kind] = explode('-', $step, 2);

        return match ($kind) {
            'grace' => self::grace($run),
            'guard' => self::caddyGuard($operation, (int) explode('-', $step, 2)[1], $run),
            'identity' => 'the account resolves: home '.self::identity($run, (int) explode('-', $step, 2)[1])['home'],
            'sibling' => $this->sibling($operation, (int) explode('-', $step, 2)[1]),
            default => throw new LogicException("Step [{$step}] runs on a Node."),
        };
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => $failed->error_code,
                'failure' => ['failed_step' => self::failedStep($failed->name, $failed->error_code), 'stderr_recorded' => false]],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null],
            default => ['status' => 'cancelled', 'error_code' => 'operation.cancelled', 'result' => []],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    /** A failed step as the Swamp chart's: a withdrawal whose pools failed is the chart's pool step. */
    public static function failedStep(string $name, ?string $code): string
    {
        return $code === self::PoolFailed && str_starts_with($name, 'withdraw-') ? 'Converge PHP-FPM pools-'.explode('-', $name, 2)[1] : self::chartStep($name);
    }

    /**
     * Refuses a withdrawal that would leave a PHP version's pool without any site, by the pools the Node serves before and after
     * it: the executor places desired pools only. A version the withdrawal leaves untouched is no reason to refuse.
     */
    private static function poolsKept(Operation $operation, int $node): void
    {
        $guard = self::guard($operation, $node);
        $versions = static fn (string $key): array => array_filter(explode(',', ValidatedData::string($guard[$key] ?? throw new EngineUnsupported('No captured pool membership.'))));
        if (array_diff($versions('php_versions'), $versions('php_versions_after')) !== []) {
            throw new EngineUnsupported('A PHP version whose last pool leaves runs on Swamp.');
        }
    }

    /** A step's name as the Swamp chart's iteration, such as `withdraw-3` → `Withdraw site, remove cert-3`. */
    public static function chartStep(string $name): string
    {
        [$kind] = explode('-', $name, 2);
        $index = explode('-', $name)[1] ?? '0';

        return (self::Labels[$kind] ?? throw new LogicException("Step [{$name}] has no chart label.")).'-'.$index;
    }

    /**
     * The grace ends 31 s after the last DNS receipt the Gateway recorded (`done_ms`, which a redelivered receipt does not move),
     * so a restart waits only what is left. No time without a receipt: the step then runs and fails.
     */
    public function waitUntilMs(Operation $operation, string $step, EngineRun $run): ?int
    {
        $done = self::lastDns($run);

        return $step === 'grace' && $done > 0 ? $done + self::GraceMs : null;
    }

    /** Runs once the engine found the grace over ([waitUntilMs]): it records how long after the DNS receipt that was. */
    private static function grace(EngineRun $run): string
    {
        $done = self::lastDns($run);
        if ($done === 0) {
            throw new RuntimeException('route.dns_grace_failed: no DNS receipt');
        }

        return 'waited '.(Engine::nowMs() - $done).' ms after the DNS receipt';
    }

    private static function lastDns(EngineRun $run): int
    {
        $done = 0;
        foreach ($run->steps as $name => $step) {
            if (str_starts_with($name, 'dns-')) {
                $done = max($done, (int) $step->done_ms);
            }
        }

        return $done;
    }

    /**
     * A TLS handshake with another private Route the Node serves, by its WireGuard address: Caddy still serves the rest.
     * Nothing to probe when the Node serves no other Route.
     */
    private function sibling(Operation $operation, int $node): string
    {
        return $this->probeSibling($node, self::domains($operation));
    }

    /**
     * A TLS handshake with another private Route the Node still serves, by its WireGuard address and the Orbit root alone.
     *
     * @param  list<string>  $withdrawn
     */
    public function probeSibling(int $node, array $withdrawn): string
    {
        $sibling = $this->sites->all()->first(static fn (DevelopmentSite $site): bool => $site->nodeId === $node && ! $site->publicListener
            && ! $site->unavailable && ! in_array($site->domain, $withdrawn, true) && preg_match(RouteEngineFlow::Domain, $site->domain) === 1
            && ! str_starts_with($site->domain, '*.'));
        if ($sibling === null) {
            return "no other Route on Node {$node}";
        }
        $address = Node::query()->whereKey($node)->value('wireguard_ip');

        return $this->create->probe(['address' => is_string($address) && $address !== '' ? $address : throw new RuntimeException("Node {$node} has no WireGuard address."),
            'domain' => $sibling->domain]);
    }

    /**
     * Refuses, before any write, a Caddyfile that holds neither the render the Gateway captured at admission nor the desired one:
     * a change outside this Route (`owned_revision_conflict`). A link in its place passes: `caddyunlink` removes it. A missing
     * Caddyfile or any other kind refuses, as main's withdrawal failed to read it.
     */
    private static function caddyGuard(Operation $operation, int $node, EngineRun $run): string
    {
        if (isset($run->steps["account-{$node}"])) {
            self::identity($run, $node);
            self::poolsInput($operation, $node, $run);
        }
        $read = self::read($run, "caddyread-{$node}");
        if ($read['kind'] === 'link') {
            return 'a link in the Caddyfile\'s place, removed before the write';
        }
        if ($read['kind'] !== 'file' || ! in_array($read['sha256'], [self::digest(self::guard($operation, $node), 'caddy'), hash('sha256', self::caddy($operation, $node))], true)) {
            throw new EngineStepRefusal('owned_revision_conflict', "The Caddyfile on Node {$node} changed outside this Route.");
        }

        return 'the Caddyfile holds the render it was captured from';
    }

    /**
     * A VPN Node's records and catalog without the Route. Each must still hold the bytes the Gateway rendered from at admission,
     * unless its read already found the desired bytes; the catalog may hold that state as Swamp's withdrawal or the canonical form
     * writes it; a link that `dnsunlink` removed is written without a guard. Before the
     * reads, a null run renders the order only to measure it.
     *
     * @return array<string, mixed>
     */
    private static function dnsInput(Operation $operation, int $index, ?EngineRun $run): array
    {
        $row = RouteExecutionProof::objects(self::plan($operation)['dns'])[$index] ?? throw new LogicException("No DNS row {$index}.");

        return self::guardedDns($operation->id, "dns-{$index}", $row, self::guard($operation, ValidatedData::integer($row['node_id'])),
            $run === null ? null : self::read($run, "dnsread-{$index}-records"), $run === null ? null : self::read($run, "dnsread-{$index}-catalog"));
    }

    /**
     * The `config.apply` of a VPN Node's records and catalog under the DNS lock, shared by every engine Route write that moves
     * private DNS (route.destroy, route.update): each file guarded by the digest the Gateway rendered from at admission (`$guard`,
     * RouteFileGuards::capture), unless its read (`file.read`, as [self::read] parses it) found the desired bytes, or, for the
     * catalog, the admitted state in Swamp's or the canonical serialization; a link the read found was removed first, so that file
     * takes no guard. Without reads it renders the order only to measure it.
     *
     * @param  array<string, mixed>  $row  The rendered records and catalog.
     * @param  array<string, mixed>  $guard
     * @param  array{kind: string, sha256: ?string}|null  $records
     * @param  array{kind: string, sha256: ?string}|null  $catalog
     * @return array<string, mixed>
     */
    public static function guardedDns(int $operationId, string $step, array $row, array $guard, ?array $records, ?array $catalog): array
    {
        $reads = ['records' => $records, 'catalog' => $catalog];
        $file = static function (string $path, string $content, string $file, string $admitted) use ($reads, $guard): array {
            $read = $reads[$file];
            // The desired catalog already in one of Swamp's serializations stays as it is: the same state, so nothing is written.
            if ($file === 'catalog' && $read !== null && $read['kind'] === 'file') {
                foreach ([RouteFileGuards::swampCatalog($content), RouteFileGuards::swampCatalogRecordsFirst($content)] as $form) {
                    if ($read['sha256'] === hash('sha256', $form)) {
                        $content = $form;
                    }
                }
            }
            $from = match (true) {
                $read === null => self::digest($guard, $admitted),
                $read['kind'] === 'link' => null,
                $read['kind'] === 'file' && $read['sha256'] === hash('sha256', $content) => $read['sha256'],
                // The admitted catalog in another writer's bytes: Swamp's withdrawal, or the canonical form.
                $read['kind'] === 'file' && $file === 'catalog' && in_array($read['sha256'], array_filter([$guard['catalog_swamp'] ?? null, $guard['catalog_swamp_records'] ?? null, $guard['catalog'] ?? null]), true) => $read['sha256'],
                default => self::digest($guard, $admitted),
            };

            return ['path' => $path, 'content' => ['blob' => ['content' => $content]], 'from_sha256' => $from, 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']];
        };

        return ['lock' => self::DnsLock, 'recovery_dir' => self::Recovery."/operation-{$operationId}/{$step}",
            'files' => [$file(self::Records, ValidatedData::string($row['records']), 'records', 'records'),
                $file(self::Catalog, ValidatedData::string($row['catalog']), 'catalog', 'catalog_file')],
            'validators' => [['kind' => 'dnsmasq', 'conf_file' => '/etc/dnsmasq.conf', 'conf_dir' => '/etc/dnsmasq.d', 'skip_suffixes' => ['.dpkg-dist', '.dpkg-old', '.dpkg-new']]],
            'units' => [['unit' => 'dnsmasq.service', 'load' => 'restart'], ['unit' => 'orbit-private-dns.service', 'load' => 'restart']]];
    }

    /**
     * One Node's Caddyfile without the Route, guarded by the digest its read answered (the guard step checked it against the
     * admission render), or unguarded after a link in its place went; validated by Caddy and reloaded on every run, so a
     * repeat after a crash still makes the withdrawal live.
     *
     * @return array<string, mixed>
     */
    private static function withdrawInput(Operation $operation, int $node, ?EngineRun $run): array
    {
        $read = $run === null ? null : self::read($run, "caddyread-{$node}");

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$operation->id}/withdraw-{$node}",
            'files' => [['path' => self::Caddyfile, 'content' => ['blob' => ['content' => self::caddy($operation, $node)]],
                'from_sha256' => $read['sha256'] ?? null, 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
            'validators' => [['kind' => 'caddy', 'config' => self::Caddyfile, 'user' => 'caddy']],
            'units' => [['unit' => 'caddy.service', 'load' => 'reload']]];
    }

    /**
     * The removal of the link a read found in a file's place, never following it. Any other kind but a plain file refuses.
     *
     * @return array<string, mixed>
     */
    private static function unlink(string $step, EngineRun $run): array
    {
        $read = self::read($run, self::readOf($step));
        if ($read['kind'] !== 'link') {
            throw new EngineStepRefusal('owned_revision_conflict', "Step [{$step}] found a {$read['kind']} in the file's place.");
        }
        $parts = explode('-', $step);

        return ['state' => 'absent', 'path' => $parts[0] === 'caddyunlink' ? self::Caddyfile : ($parts[2] === 'records' ? self::Records : self::Catalog)];
    }

    /**
     * The account the Node serves the Route's sites as, in the executor's shape.
     */
    private static function account(Operation $operation, int $node): string
    {
        $nodes = is_array(self::plan($operation)['nodes'] ?? null) ? self::plan($operation)['nodes'] : [];
        $account = ValidatedData::object($nodes[$node] ?? [])['account'] ?? null;

        return is_string($account) && preg_match(RouteEngineFlow::Name, $account) === 1 ? $account : throw new EngineUnsupported("Node {$node} has no account in the executor's shape.");
    }

    /**
     * What `account.read` answered for the Node's account. An absent account refuses: nothing is written or removed for it.
     *
     * @return array{gid: int, group: string, home: string}
     */
    private static function identity(EngineRun $run, int $node): array
    {
        $read = json_decode((string) $run->output("account-{$node}"), true);
        if (! is_array($read) || ($read['state'] ?? null) !== 'present') {
            throw new EngineStepRefusal('account.absent', "Node {$node} does not resolve the Route's account.");
        }
        $home = $read['home'] ?? null;
        if (! is_int($read['gid'] ?? null) || ! is_string($read['group'] ?? null) || ! is_string($home) || ! str_starts_with($home, '/') || str_contains($home, '..')) {
            throw new LogicException("Step [account-{$node}] answered no account in the expected shape.");
        }

        return ['gid' => $read['gid'], 'group' => $read['group'], 'home' => rtrim($home, '/')];
    }

    /**
     * The Node's PHP-FPM pools without the Route, as the Gateway rendered them, each with the shared pool's render at admission
     * (`php:<version>`) when it has one.
     *
     * @return list<array{version: string, user: ?string, path: string, content: string, from: ?string}>
     */
    private static function pools(Operation $operation, int $node): array
    {
        $plan = ValidatedData::object(self::plan($operation)['pools']);
        $mine = static fn (string $list): array => array_values(array_filter(RouteExecutionProof::objects($plan[$list] ?? []),
            static fn (array $row): bool => ValidatedData::integer($row['node_id']) === $node));
        $guard = self::guard($operation, $node);

        return array_map(static function (array $pool) use ($guard): array {
            $version = ValidatedData::string($pool['version']);
            $user = is_string($pool['user']) ? $pool['user'] : null;
            $from = $user === null && is_string($guard['php:'.$version] ?? null) ? $guard['php:'.$version] : null;

            return ['version' => $version, 'user' => $user, 'path' => $user === null ? "/etc/php/{$version}/fpm/pool.d/orbit-scopes.conf" : "/etc/orbit/php-fpm/{$user}/generated/pool.conf",
                'content' => ValidatedData::string(ValidatedData::object(ValidatedData::object($pool['content'])['blob'])['content']), 'from' => $from];
        }, RouteEngineFlow::pools($mine('php_files'), $mine('php_tests'), $mine('php_reloads')));
    }

    /**
     * The pools rendered whole for this Node (what withdraw.rs `merge_pool` did on the Node): the account's group as its gid and
     * its home in place. A shared pool must still hold its render at admission or the desired one, its group as the gid or the
     * group's name, else `owned_revision_conflict`; a guarded pool that is absent stays absent. Each file is guarded by its read.
     *
     * @return array<string, mixed>
     */
    private static function poolsInput(Operation $operation, int $node, ?EngineRun $run): array
    {
        $identity = $run === null ? ['gid' => 0, 'group' => 'root', 'home' => '/root'] : self::identity($run, $node);
        $render = static fn (string $text, string $group): string => str_replace([SharedPhpPoolInput::Group, SharedPhpPoolInput::Home],
            [$group, $identity['home']], $text);
        $files = $validators = $units = [];
        foreach (self::pools($operation, $node) as $index => $pool) {
            $read = $run === null ? ['kind' => 'absent', 'sha256' => null] : self::read($run, "poolread-{$node}-{$index}");
            if ($read['kind'] !== 'absent' && $read['kind'] !== 'file') {
                throw new EngineStepRefusal('owned_revision_conflict', "A {$read['kind']} is in the place of {$pool['path']}.");
            }
            if ($pool['from'] !== null) {
                if ($read['kind'] === 'absent') {
                    continue;
                }
                $known = [];
                foreach ([$pool['from'], $pool['content']] as $text) {
                    foreach (self::forms(str_replace(SharedPhpPoolInput::Home, $identity['home'], $text), [(string) $identity['gid'], $identity['group']]) as $form) {
                        $known[hash('sha256', $form)] = true;
                    }
                }
                if (! isset($known[(string) $read['sha256']])) {
                    throw new EngineStepRefusal('owned_revision_conflict', "{$pool['path']} changed outside this Route.");
                }
            }
            $files[] = ['path' => $pool['path'], 'content' => ['blob' => ['content' => $render($pool['content'], (string) $identity['gid'])]],
                'from_sha256' => $read['sha256'], 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']];
            $validators[] = $pool['user'] === null ? ['kind' => 'php-fpm', 'version' => $pool['version']]
                : ['kind' => 'php-fpm', 'version' => $pool['version'], 'fpm_config' => "/etc/orbit/php-fpm/{$pool['user']}/generated/php-fpm.conf",
                    'ini_scan_dir' => ["/etc/php/{$pool['version']}/fpm/conf.d", "/etc/orbit/php-fpm/{$pool['user']}/generated"]];
            $units[] = ['unit' => $pool['user'] === null ? "php{$pool['version']}-fpm.service" : "orbit-{$pool['user']}-php{$pool['version']}-fpm.service", 'load' => 'reload'];
        }

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$operation->id}/pools-{$node}",
            'files' => $files, 'validators' => $validators, 'units' => $units];
    }

    /** The most scopes a shared pool may hold on the engine: each scope's group has two forms, so the guard renders 2^n files. */
    public const int PoolFormScopes = 8;

    /** A shared pool with more scopes than the guard renders the forms of runs on Swamp. */
    private static function poolForms(Operation $operation, int $node): void
    {
        foreach (self::pools($operation, $node) as $pool) {
            foreach (array_filter([$pool['from'], $pool['content']]) as $text) {
                if (count(self::sections($text)[1]) > self::PoolFormScopes) {
                    throw new EngineUnsupported('A shared pool with more scopes than the guard renders runs on Swamp.');
                }
            }
        }
    }

    /**
     * Every file the pool writers produce from one render: each scope's group as the gid or the group's name, independently (Swamp's
     * merge keeps an unchanged scope's live bytes, so a pool can mix both), and the render with or without the blank line that
     * separated its last scope from a scope a merge removed since.
     *
     * @param  list<string>  $groups
     * @return list<string>
     */
    public static function forms(string $text, array $groups): array
    {
        [$prefix, $scopes] = self::sections($text);
        $files = [$prefix];
        foreach ($scopes as $scope) {
            $next = [];
            foreach ($files as $file) {
                foreach (array_unique($groups) as $group) {
                    $next[] = $file.str_replace(SharedPhpPoolInput::Group, $group, $scope);
                }
            }
            $files = $next;
        }
        $forms = [];
        foreach ($files as $file) {
            $bare = rtrim($file, "\n")."\n";
            array_push($forms, $file, $bare, $bare."\n");
        }

        return array_values(array_unique($forms));
    }

    /**
     * A pool file as its text before the first scope and each `[scope]` section with its lines, as the writers split it.
     *
     * @return array{string, list<string>}
     */
    private static function sections(string $text): array
    {
        $prefix = '';
        $scopes = [];
        foreach (preg_split('/(?<=\n)/', $text, -1, PREG_SPLIT_NO_EMPTY) ?: [] as $line) {
            if (str_starts_with(trim($line), '[')) {
                $scopes[] = $line;
            } elseif ($scopes === []) {
                $prefix .= $line;
            } else {
                $scopes[array_key_last($scopes)] .= $line;
            }
        }

        return [$prefix, $scopes];
    }

    /**
     * The Caddyfile the Gateway captured at admission, put back after a pool failed, guarded by the withdrawal just written.
     *
     * @return array<string, mixed>
     */
    private static function caddyBack(Operation $operation, int $node): array
    {
        $captured = self::guard($operation, $node)['caddy_content'] ?? null;
        if (! is_string($captured) || hash('sha256', $captured) !== self::digest(self::guard($operation, $node), 'caddy')) {
            throw new LogicException("Node {$node} has no captured Caddyfile.");
        }

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$operation->id}/caddyback-{$node}",
            'files' => [['path' => self::Caddyfile, 'content' => ['blob' => ['content' => $captured]], 'from_sha256' => hash('sha256', self::caddy($operation, $node)),
                'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
            'validators' => [['kind' => 'caddy', 'config' => self::Caddyfile, 'user' => 'caddy']],
            'units' => [['unit' => 'caddy.service', 'load' => 'reload']]];
    }

    /**
     * The Route's leaf scopes on this Node.
     *
     * @return list<string>
     */
    private static function leaves(Operation $operation, int $node): array
    {
        $account = null;
        $leaves = [];
        foreach (RouteExecutionProof::objects(self::plan($operation)['cleanup']) as $row) {
            if (ValidatedData::integer($row['node_id']) !== $node) {
                continue;
            }
            $leaf = ValidatedData::object($row['leaf']);
            $account ??= self::account($operation, $node);
            $scope = ValidatedData::string($leaf['scope']);
            if (ValidatedData::string($leaf['user']) !== $account || preg_match(RouteEngineFlow::Scope, $scope) !== 1 || str_contains($scope, '..')) {
                throw new EngineUnsupported('A leaf outside the account or scope shape runs on Swamp.');
            }
            $leaves[] = $scope;
        }

        return array_values(array_unique($leaves));
    }

    /**
     * One leaf folder gone with its content: the Caddy copy, or the account's copy in its home as the Node resolves it.
     *
     * @return array<string, mixed>
     */
    private static function leafInput(Operation $operation, int $node, int $index, bool $home, EngineRun $run): array
    {
        $scope = self::leaves($operation, $node)[$index] ?? throw new LogicException("No leaf {$index} on Node {$node}.");

        return ['state' => 'absent', 'recursive' => true, 'path' => $home ? self::identity($run, $node)['home']."/.orbit/certificates/{$scope}" : self::Certificates."/{$scope}"];
    }

    /** The read step an unlink step follows: `dnsunlink-0-records` → `dnsread-0-records`, `caddyunlink-3` → `caddyread-3`. */
    private static function readOf(string $step): string
    {
        return str_replace(['dnsunlink-', 'caddyunlink-'], ['dnsread-', 'caddyread-'], $step);
    }

    /** The Caddyfile the Node serves once the Route is gone, as the Gateway rendered it. */
    private static function caddy(Operation $operation, int $node): string
    {
        $caddy = array_values(array_filter(RouteExecutionProof::objects(ValidatedData::object(self::plan($operation)['retire'])['caddy'] ?? []),
            static fn (array $row): bool => ValidatedData::integer($row['node_id']) === $node));

        return $caddy === [] ? throw new EngineUnsupported("Node {$node} has no rendered Caddyfile to withdraw from.") : ValidatedData::string(end($caddy)['content']);
    }

    /**
     * What a `file.read` step found: `absent`, a plain `file` with its digest, a `link`, or another kind by its type.
     *
     * @return array{kind: string, sha256: ?string}
     */
    public static function read(EngineRun $run, string $step): array
    {
        $read = json_decode((string) $run->output($step), true);
        if (! is_array($read) || ! in_array($read['state'] ?? null, ['absent', 'present'], true)) {
            throw new LogicException("Step [{$step}] has no read.");
        }
        if ($read['state'] === 'absent') {
            return ['kind' => 'absent', 'sha256' => null];
        }
        $type = is_string($read['type'] ?? null) ? $read['type'] : 'unknown';
        if ($type === 'file' && ! is_string($read['sha256'] ?? null)) {
            throw new LogicException("Step [{$step}] read a file without its digest.");
        }

        return ['kind' => $type === 'symlink' ? 'link' : $type, 'sha256' => $type === 'file' ? $read['sha256'] : null];
    }

    /**
     * Each Node with work is a development Node: an app-dev Node serves the Route, a VPN Node answers its names. Anything else
     * runs on Swamp (ORB-6337).
     *
     * @param  list<int>  $serving
     * @param  list<int>  $vpns
     */
    private static function development(array $serving, array $vpns): void
    {
        $has = static fn (int $node, RoleName $role): bool => Node::query()->whereKey($node)
            ->whereHas('roles', static fn ($query) => $query->where('role', $role)->where('status', LifecycleStatus::Active))->exists();
        foreach ($serving as $node) {
            if (! $has($node, RoleName::AppDev)) {
                throw new EngineUnsupported("Node {$node} is no development Node.");
            }
        }
        foreach ($vpns as $node) {
            if (! $has($node, RoleName::Vpn)) {
                throw new EngineUnsupported("Node {$node} is no VPN Node.");
            }
        }
    }

    /**
     * The names the Route served. A replacement (it restores the old domain's URL and DNS) runs on Swamp.
     *
     * @return list<string>
     */
    private static function domains(Operation $operation): array
    {
        $routes = RouteExecutionProof::objects(ValidatedData::object($operation->input['route_removal'] ?? [])['routes'] ?? []);
        if (count($routes) !== 1 || ($routes[0]['replacement_of'] ?? null) !== null) {
            throw new EngineUnsupported('A replacement or a multi-Route removal runs on Swamp.');
        }
        $domain = ValidatedData::string($routes[0]['domain']);

        return preg_match(RouteEngineFlow::Domain, $domain) === 1 ? [$domain] : throw new EngineUnsupported('A domain outside the executor\'s shape runs on Swamp.');
    }

    /**
     * The digests of the whole files the Gateway rendered from at admission (NativeRouteRemovalAdmission `route_guards`).
     *
     * @return array<string, mixed>
     */
    public static function guard(Operation $operation, int $node): array
    {
        $guards = is_array($operation->input['route_guards'] ?? null) ? $operation->input['route_guards'] : [];

        return is_array($guards[$node] ?? null) ? ValidatedData::object($guards[$node]) : throw new EngineUnsupported("Node {$node} has no captured file digests.");
    }

    /** @param array<string, mixed> $guard */
    public static function digest(array $guard, string $file): string
    {
        $digest = $guard[$file] ?? null;

        return is_string($digest) && preg_match('/\A[0-9a-f]{64}\z/D', $digest) === 1 ? $digest : throw new EngineUnsupported("No captured {$file} digest.");
    }

    /** @return array<string, mixed> */
    private static function plan(Operation $operation): array
    {
        return ValidatedData::object(ValidatedData::object($operation->input['route_lifecycle'] ?? [])['plan'] ?? []);
    }
}
