<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Support\ValidatedData;
use LogicException;

/**
 * A private Route withdrawal ([RouteWithdrawal]) composed of host primitives, which engine route.destroy and instance.destroy's
 * Route steps share (docs/cli/route/engine/destroy.mmd):
 *
 * - `account-<node>`, `identity-<node>`: `account.read` of the account whose pools or leaves change, refused when absent;
 * - `dnsread-<i>-records`, `dnsread-<i>-catalog`: `file.read` of each VPN Node's dnsmasq records and private DNS catalog;
 * - `dnsunlink-<i>-records`, `dnsunlink-<i>-catalog`: `file.ensure` absent of a link a read found in a file's place, only then;
 * - `dns-<i>`: `config.apply` of both files under the DNS lock, guarded by the digests the Gateway rendered from at admission;
 *   dnsmasq tests them and both DNS services restart;
 * - `caddyread-<node>`, `poolread-<node>-<i>`: `file.read` of the Caddyfile and each pool on each Node that served the Route;
 * - `guard-<node>`: the Gateway reads the Caddyfile's bytes when the Node reports `file.read_content` (CaddyfileContentRead) and
 *   refuses a change to the Route's own site blocks ([CaddyfileGroups]); on any other Node it refuses a Caddyfile that holds neither the
 *   render it captured at admission nor the desired one;
 * - `caddyunlink-<node>`: `file.ensure` absent of a link in the Caddyfile's place, only then;
 * - `withdraw-<node>`: `config.apply` of the Caddyfile under the Node's publication lock, validated and reloaded: the bytes the
 *   guard read without the Route's own site blocks, guarded by their digest, or the Gateway's render on a Node that reads no content;
 * - `poll-<node>`: `http.probe` of Caddy's admin API until no withdrawn name is in its live configuration;
 * - `pools-<node>`, `caddyback-<node>`: the pools, and the captured Caddyfile back only after they failed;
 * - `leaf-<node>-<i>`, `leafhome-<node>-<i>`: `file.ensure` absent of each leaf folder;
 * - `sibling-<node>`: a TLS handshake with another Route on that Node, so Caddy still serves the rest.
 *
 * Each read's receipt is the step's output, so a retry sends the same guard.
 */
final readonly class RouteWithdrawalSteps
{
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

    /** The guard's budget, from its first send: a run of it again after a lost worker has only what is left. */
    public const int GuardBudgetMs = 30_000;

    /** The part of the guard's 30 s budget its content read may take. */
    public const float ContentReadSeconds = 20.0;

    /** The part of the guard's 30 s budget the wait for a readable executor report may take. */
    public const float ReportReadSeconds = 8.0;

    /** The most scopes a shared pool may hold on the engine: each scope's group has two forms, so the guard renders 2^n files. */
    public const int PoolFormScopes = 8;

    /** The step kinds this composition runs, which a flow maps onto its chart. */
    public const array Kinds = ['account', 'identity', 'dnsread', 'dnsunlink', 'dns', 'caddyread', 'poolread', 'guard', 'caddyunlink',
        'withdraw', 'poll', 'pools', 'caddyback', 'leaf', 'leafhome', 'sibling'];

    /**
     * The DNS steps, then the Node steps after `$between` (route.destroy's grace, which depends on the DNS steps). Nothing starts
     * unless every order signs within the limit.
     *
     * @param  callable(list<string>): list<StepSpec>  $between  The steps between the DNS and the Caddyfile reads, given the DNS steps.
     * @return list<StepSpec>
     */
    public static function steps(RouteWithdrawal $withdrawal, callable $between): array
    {
        $steps = $dns = $identities = [];
        // The accounts are read, and an absent or unreadable one refuses, before any step changes a file.
        foreach ($withdrawal->nodes as $node) {
            if ($withdrawal->pools($node) !== [] || $withdrawal->leaves($node) !== []) {
                $withdrawal->account($node);
                $steps[] = new StepSpec("account-{$node}", $node, 'account.read', (string) $node, budgetMs: 60_000, resendMs: 10_000);
                $steps[] = new StepSpec($identities[] = "identity-{$node}", 0, 'route.guard', 'gateway', ["account-{$node}"], budgetMs: 30_000);
            }
        }
        foreach ($withdrawal->vpns() as $index => $vpn) {
            RouteDestroyEngineFlow::digest($withdrawal->guard($vpn), 'records');
            RouteDestroyEngineFlow::digest($withdrawal->guard($vpn), 'catalog_file');
            $unlinks = [];
            foreach (['records', 'catalog'] as $file) {
                $steps[] = new StepSpec("dnsread-{$index}-{$file}", $vpn, 'file.read', (string) $vpn, budgetMs: 60_000, resendMs: 10_000);
                $steps[] = new StepSpec($unlinks[] = "dnsunlink-{$index}-{$file}", $vpn, 'file.ensure', (string) $vpn, ["dnsread-{$index}-{$file}", ...$identities], budgetMs: 60_000, resendMs: 10_000);
            }
            RouteEngineFlow::fits(self::dnsInput($withdrawal, $index, null));
            $steps[] = $dns[] = new StepSpec("dns-{$index}", $vpn, 'config.apply', (string) $vpn, $unlinks, budgetMs: 120_000, resendMs: 20_000);
        }
        $extra = $between(array_map(static fn (StepSpec $step): string => $step->name, $dns));
        array_push($steps, ...$extra);
        $after = $extra !== [] ? array_map(static fn (StepSpec $step): string => $step->name, $extra)
            : [...$identities, ...array_map(static fn (StepSpec $step): string => $step->name, $dns)];
        foreach ($withdrawal->nodes as $node) {
            self::poolsKept($withdrawal, $node);
            RouteDestroyEngineFlow::digest($withdrawal->guard($node), 'caddy');
            RouteEngineFlow::fits(self::withdrawInput($withdrawal, $node, null));
            RouteEngineFlow::fits(self::pollInput($withdrawal));
            $pools = $withdrawal->pools($node);
            $leaves = $withdrawal->leaves($node);
            $reads = ["caddyread-{$node}"];
            $steps[] = new StepSpec("caddyread-{$node}", $node, 'file.read', (string) $node, $after, budgetMs: 60_000, resendMs: 10_000);
            if (in_array("identity-{$node}", $identities, true)) {
                $reads[] = "identity-{$node}";
            }
            foreach (array_keys($pools) as $index) {
                $steps[] = new StepSpec($reads[] = "poolread-{$node}-{$index}", $node, 'file.read', (string) $node, $after, budgetMs: 60_000, resendMs: 10_000);
            }
            $steps[] = new StepSpec("guard-{$node}", 0, 'route.guard', 'gateway', $reads, budgetMs: self::GuardBudgetMs);
            $steps[] = new StepSpec("caddyunlink-{$node}", $node, 'file.ensure', (string) $node, ["guard-{$node}"], budgetMs: 60_000, resendMs: 10_000);
            $steps[] = new StepSpec("withdraw-{$node}", $node, 'config.apply', (string) $node, ["caddyunlink-{$node}"], budgetMs: 600_000, resendMs: 30_000);
            $steps[] = new StepSpec($last = "poll-{$node}", $node, 'http.probe', (string) $node, ["withdraw-{$node}"], budgetMs: 60_000, resendMs: 10_000);
            // The pools converge once Caddy no longer routes to the scope, as the Swamp chart's pool step follows its withdrawal. A
            // pool that fails its write, test or reload is put back by config.apply, and the Caddyfile the Gateway captured at
            // admission goes back too, so the Route keeps serving as on main (`caddyback`, only after that failure).
            if ($pools !== []) {
                self::poolForms($withdrawal, $node);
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

    /** @return array<string, mixed> */
    public static function input(RouteWithdrawal $withdrawal, string $step, EngineRun $run): array
    {
        $parts = explode('-', $step);
        $index = (int) ($parts[1] ?? 0);

        return match ($parts[0]) {
            'dnsread' => ['path' => $parts[2] === 'records' ? self::Records : self::Catalog],
            'dns' => self::dnsInput($withdrawal, $index, $run),
            'caddyread' => ['path' => self::Caddyfile],
            'dnsunlink', 'caddyunlink' => self::unlink($step, $run),
            'account' => ['user' => $withdrawal->account($index)],
            'poolread' => ['path' => $withdrawal->pools($index)[(int) $parts[2]]['path']],
            'pools' => self::poolsInput($withdrawal, $index, $run),
            'caddyback' => self::caddyBack($withdrawal, $index, $run),
            'leaf', 'leafhome' => self::leafInput($withdrawal, $index, (int) $parts[2], $parts[0] === 'leafhome', $run),
            'withdraw' => self::withdrawInput($withdrawal, $index, $run),
            'poll' => self::pollInput($withdrawal),
            default => throw new LogicException("Step [{$step}] is a Gateway step."),
        };
    }

    /**
     * The public code of a failed step, as main's `dns.publish_records` and `route.withdraw_site` answered it for the same work:
     * a DNS write's dnsmasq test is `dns.check_failed`, its restart `dns.restart_failed`; a pool's `route.pool_failed`; the
     * Caddy read-back `route.withdraw_unverified`; any other write or read of the site, or an absent account, `route.withdraw_failed`. A guard conflict
     * and the sibling probe keep their own codes; the primitive's code stays in the journal.
     */
    public static function mainCode(string $step, ?string $code): ?string
    {
        // The publication lock of the Caddy and pool writes, as route.withdraw_site answered it (`crate::lock::exclusive`).
        $lock = ['host.lock_busy' => 'caddy.publish_busy', 'host.lock_invalid' => 'route.publish_lock_invalid', 'host.lock_failed' => 'route.publish_lock_failed'];
        if (isset($lock[$code ?? '']) && in_array(explode('-', $step, 2)[0], ['withdraw', 'pools', 'caddyback'], true)) {
            return $lock[$code];
        }
        // The DNS lock, as dns.publish_records answered it.
        $dnsLock = ['host.lock_busy' => 'dns.publish_busy', 'host.lock_invalid' => 'dns.publish_lock_invalid', 'host.lock_failed' => 'dns.publish_lock_failed'];
        if (isset($dnsLock[$code ?? '']) && explode('-', $step, 2)[0] === 'dns') {
            return $dnsLock[$code];
        }
        if ($code === null || ! preg_match('/\A(config|file|account|http)\./', $code)) {
            return $code;
        }

        return match (explode('-', $step, 2)[0]) {
            'dns', 'dnsread', 'dnsunlink' => match ($code) {
                'config.validate_failed' => 'dns.check_failed',
                'config.load_failed' => 'dns.restart_failed',
                'config.recovery_pending' => 'dns.publish_busy',
                default => 'dns.write_failed',
            },
            'pools', 'caddyback' => 'route.pool_failed',
            'poll' => 'route.withdraw_unverified',
            'sibling' => $code,
            default => $code === 'config.recovery_pending' ? 'caddy.publish_busy' : 'route.withdraw_failed',
        };
    }

    /** A removal of a link runs only when the read found a link in the file's place (or another kind, which its input refuses). */
    public static function needed(RouteWithdrawal $withdrawal, string $step, EngineRun $run): bool
    {
        $kind = explode('-', $step, 2)[0];

        if ($kind === 'caddyback') {
            // Any failed pool convergence puts the Caddyfile captured at admission back, so the Route keeps serving, as on main.
            return ($run->steps['pools-'.explode('-', $step)[1]] ?? null)?->status === 'failed';
        }
        if ($kind === 'pools') {
            return self::poolsInput($withdrawal, (int) explode('-', $step)[1], $run)['files'] !== [];
        }

        return ! in_array($kind, ['dnsunlink', 'caddyunlink'], true) || ! in_array(self::read($run, self::readOf($step))['kind'], ['absent', 'file'], true);
    }

    /**
     * A Gateway check a flow may run after both `dnsread-<i>-…` steps and before either `dnsunlink-<i>-…`, so neither file changes
     * unless both pass: each file is a link (removed next, never followed) or a plain file the `dns-<i>` write admits ([self::input]:
     * the admitted state as rendered, in Swamp's or the canonical form, or the desired bytes). Anything else, at either path,
     * refuses `owned_revision_conflict`. route.update runs it as `dnsguard-<i>`.
     */
    public static function dnsGuard(RouteWithdrawal $withdrawal, int $index, EngineRun $run): string
    {
        $files = array_column(RouteExecutionProof::objects(self::dnsInput($withdrawal, $index, $run)['files']), 'from_sha256', 'path');
        foreach ([self::Records => 'records', self::Catalog => 'catalog'] as $path => $file) {
            $read = self::read($run, "dnsread-{$index}-{$file}");
            if ($read['kind'] !== 'link' && ($read['kind'] !== 'file' || $files[$path] !== $read['sha256'])) {
                throw new EngineStepRefusal('owned_revision_conflict', "The {$file} file on VPN Node {$withdrawal->dnsRow($index)['node']} changed outside this Route.");
            }
        }

        return 'both DNS files hold what the write was admitted against';
    }

    /** A Gateway step of the composition; each flow probes its own `sibling-<node>` (RouteDestroyEngineFlow::probeSibling). */
    public static function local(RouteWithdrawal $withdrawal, string $step, EngineRun $run): string
    {
        [$kind] = explode('-', $step, 2);
        $node = (int) (explode('-', $step, 2)[1] ?? 0);

        return match ($kind) {
            'guard' => self::caddyGuard($withdrawal, $node, $run),
            'identity' => 'the account resolves: home '.self::identity($run, $node)['home'],
            default => throw new LogicException("Step [{$step}] runs on a Node."),
        };
    }

    /**
     * Caddy's admin API polled until its live configuration names none of the withdrawn names.
     *
     * @return array<string, mixed>
     */
    private static function pollInput(RouteWithdrawal $withdrawal): array
    {
        return ['url' => self::Admin, 'budget_ms' => self::AdminBudgetMs,
            'lacks' => array_map(static fn (string $domain): string => '"'.$domain.'"', $withdrawal->domains)];
    }

    /**
     * Refuses a withdrawal that would leave a PHP version's pool without any site, by the pools the Node serves before and after
     * it: the executor places desired pools only. A version the withdrawal leaves untouched is no reason to refuse.
     */
    private static function poolsKept(RouteWithdrawal $withdrawal, int $node): void
    {
        $guard = $withdrawal->guard($node);
        $versions = static fn (string $key): array => array_filter(explode(',', ValidatedData::string($guard[$key] ?? throw new EngineUnsupported('No captured pool membership.'))));
        if (array_diff($versions('php_versions'), $versions('php_versions_after')) !== []) {
            throw new EngineUnsupported('A PHP version whose last pool leaves runs on Swamp.');
        }
    }

    /**
     * Refuses, before any write, a change outside this Route (`owned_revision_conflict`). A Node that reports `file.read_content`
     * answers the Caddyfile's bytes, which the guard records as its output: the withdrawal cuts only the Route's own site blocks out
     * of them, and refuses when one of them is still served in another form, so every other byte, another Route's blocks that
     * Swamp's merge or any other writer put there meanwhile included, keeps its place. On any other Node the Caddyfile must hold the render the Gateway captured at admission or
     * the desired one. A link in its place passes: `caddyunlink` removes it. A missing Caddyfile or any other kind refuses, as
     * main's withdrawal failed to read it.
     */
    private static function caddyGuard(RouteWithdrawal $withdrawal, int $node, EngineRun $run): string
    {
        if (isset($run->steps["account-{$node}"])) {
            self::identity($run, $node);
            self::poolsInput($withdrawal, $node, $run);
        }
        $read = self::read($run, "caddyread-{$node}");
        if ($read['kind'] === 'link') {
            return 'a link in the Caddyfile\'s place, removed before the write';
        }
        $content = app(CaddyfileContentRead::class);
        // Each wait ends by the step's budget, counted from its first send, so a run of the step again gets no fresh one.
        $step = $run->steps["guard-{$node}"] ?? null;
        $end = hrtime(true) / 1e9 + (($step?->first_sent_ms ?? Engine::nowMs()) + ($step?->budget_ms ?? self::GuardBudgetMs) - Engine::nowMs()) / 1000;
        if ($read['kind'] === 'file' && $content->available($node, min($end, hrtime(true) / 1e9 + self::ReportReadSeconds))) {
            // The bytes may be newer than the digest read: a writer that replaced the file since is read whole, as it is now.
            $live = $content->read($node, min($end, hrtime(true) / 1e9 + self::ContentReadSeconds));
            if ($live['kind'] !== 'file') {
                throw new EngineStepRefusal('owned_revision_conflict', "The Caddyfile on Node {$node} changed outside this Route.");
            }
            self::withdrawn($withdrawal, $node, (string) $live['content']);

            return json_encode(['sha256' => $live['sha256'], 'content' => $live['content']], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
        }
        if ($read['kind'] !== 'file' || ! in_array($read['sha256'], [RouteDestroyEngineFlow::digest($withdrawal->guard($node), 'caddy'), hash('sha256', $withdrawal->caddy($node))], true)) {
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
    private static function dnsInput(RouteWithdrawal $withdrawal, int $index, ?EngineRun $run): array
    {
        $row = $withdrawal->dnsRow($index);
        $guard = $withdrawal->guard($row['node']);
        $file = static function (string $path, string $content, string $file, string $admitted) use ($run, $index, $guard): array {
            $read = $run === null ? null : self::read($run, "dnsread-{$index}-{$file}");
            // A catalog Swamp already wrote in its canonical bytes of the desired state (a retry, or names never published) is
            // kept byte for byte: the write holds those bytes and changes nothing.
            if ($file === 'catalog' && $read !== null && $read['kind'] === 'file' && $read['sha256'] === RouteFileGuards::catalogDigest($content)) {
                $content = RouteFileGuards::canonicalCatalog($content);
            }
            $from = match (true) {
                $read === null => RouteDestroyEngineFlow::digest($guard, $admitted),
                $read['kind'] === 'link' => null,
                $read['kind'] === 'file' && $read['sha256'] === hash('sha256', $content) => $read['sha256'],
                // The admitted catalog in another writer's bytes: main's Swamp form, or the canonical form Swamp's writers produce.
                $read['kind'] === 'file' && $file === 'catalog' && in_array($read['sha256'], array_filter([$guard['catalog_swamp'] ?? null, $guard['catalog'] ?? null]), true) => $read['sha256'],
                default => RouteDestroyEngineFlow::digest($guard, $admitted),
            };

            return ['path' => $path, 'content' => ['blob' => ['content' => $content]], 'from_sha256' => $from, 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']];
        };

        return ['lock' => self::DnsLock, 'recovery_dir' => self::Recovery."/operation-{$withdrawal->operationId}/dns-{$index}",
            'files' => [$file(self::Records, $row['records'], 'records', 'records'), $file(self::Catalog, $row['catalog'], 'catalog', 'catalog_file')],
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
    private static function withdrawInput(RouteWithdrawal $withdrawal, int $node, ?EngineRun $run): array
    {
        $read = $run === null ? null : self::read($run, "caddyread-{$node}");
        $live = $run === null ? null : self::live($run, $node);

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$withdrawal->operationId}/withdraw-{$node}",
            'files' => [['path' => self::Caddyfile, 'content' => ['blob' => ['content' => $live === null ? $withdrawal->caddy($node)
                : self::withdrawn($withdrawal, $node, $live['content'])]],
                'from_sha256' => $live['sha256'] ?? $read['sha256'] ?? null, 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
            'validators' => [['kind' => 'caddy', 'config' => self::Caddyfile, 'user' => 'caddy']],
            'units' => [['unit' => 'caddy.service', 'load' => 'reload']]];
    }

    /**
     * The bytes and digest of the Caddyfile the guard read, or null when the Node reads no content (the guard's output is a note).
     *
     * @return array{sha256: string, content: string}|null
     */
    private static function live(EngineRun $run, int $node): ?array
    {
        $live = json_decode((string) $run->output("guard-{$node}"), true);

        return is_array($live) && is_string($live['sha256'] ?? null) && is_string($live['content'] ?? null)
            ? ['sha256' => $live['sha256'], 'content' => $live['content']] : null;
    }

    /** The Caddyfile the Node holds without the Route's own site blocks, from the render captured at admission and the desired one. */
    private static function withdrawn(RouteWithdrawal $withdrawal, int $node, string $live): string
    {
        $captured = $withdrawal->guard($node)['caddy_content'] ?? null;
        if (! is_string($captured)) {
            throw new LogicException("Node {$node} has no captured Caddyfile.");
        }

        return CaddyfileGroups::withdraw($captured, $withdrawal->caddy($node), $live, $node);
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
            throw new EngineStepRefusal('owned_revision_conflict', "Step [{$step}] found no file or link in the file's place.", "Step [{$step}] found a {$read['kind']} in the file's place.");
        }
        $parts = explode('-', $step);

        return ['state' => 'absent', 'path' => $parts[0] === 'caddyunlink' ? self::Caddyfile : ($parts[2] === 'records' ? self::Records : self::Catalog)];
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
     * The pools rendered whole for this Node (what withdraw.rs `merge_pool` did on the Node): the account's group as its gid and
     * its home in place. A shared pool must still hold its render at admission or the desired one, its group as the gid or the
     * group's name, else `owned_revision_conflict`; a guarded pool that is absent stays absent. Each file is guarded by its read.
     *
     * @return array<string, mixed>
     */
    private static function poolsInput(RouteWithdrawal $withdrawal, int $node, ?EngineRun $run): array
    {
        $identity = $run === null ? ['gid' => 0, 'group' => 'root', 'home' => '/root'] : self::identity($run, $node);
        $render = static fn (string $text, string $group): string => str_replace([SharedPhpPoolInput::Group, SharedPhpPoolInput::Home],
            [$group, $identity['home']], $text);
        $files = $validators = $units = [];
        foreach ($withdrawal->pools($node) as $index => $pool) {
            $read = $run === null ? ['kind' => 'absent', 'sha256' => null] : self::read($run, "poolread-{$node}-{$index}");
            if ($read['kind'] !== 'absent' && $read['kind'] !== 'file') {
                throw new EngineStepRefusal('owned_revision_conflict', "Pool {$index} on Node {$node} is neither a file nor absent.", "A {$read['kind']} is in the place of {$pool['path']}.");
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
                    throw new EngineStepRefusal('owned_revision_conflict', "Pool {$index} on Node {$node} changed outside this Route.", "{$pool['path']} changed outside this Route.");
                }
            }
            $files[] = ['path' => $pool['path'], 'content' => ['blob' => ['content' => $render($pool['content'], (string) $identity['gid'])]],
                'from_sha256' => $read['sha256'], 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']];
            $validators[] = $pool['user'] === null ? ['kind' => 'php-fpm', 'version' => $pool['version']]
                : ['kind' => 'php-fpm', 'version' => $pool['version'], 'fpm_config' => "/etc/orbit/php-fpm/{$pool['user']}/generated/php-fpm.conf",
                    'ini_scan_dir' => ["/etc/php/{$pool['version']}/fpm/conf.d", "/etc/orbit/php-fpm/{$pool['user']}/generated"]];
            $units[] = ['unit' => $pool['user'] === null ? "php{$pool['version']}-fpm.service" : "orbit-{$pool['user']}-php{$pool['version']}-fpm.service", 'load' => 'reload'];
        }

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$withdrawal->operationId}/pools-{$node}",
            'files' => $files, 'validators' => $validators, 'units' => $units];
    }

    /** A shared pool with more scopes than the guard renders the forms of runs on Swamp. */
    private static function poolForms(RouteWithdrawal $withdrawal, int $node): void
    {
        foreach ($withdrawal->pools($node) as $pool) {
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
     * The Caddyfile the guard read, or on a Node that reads no content the one the Gateway captured at admission, put back after a
     * pool failed, guarded by the withdrawal just written.
     *
     * @return array<string, mixed>
     */
    private static function caddyBack(RouteWithdrawal $withdrawal, int $node, EngineRun $run): array
    {
        $live = self::live($run, $node);
        if ($live !== null) {
            // The bytes the guard read go back, guarded by what the withdrawal wrote from them.
            return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$withdrawal->operationId}/caddyback-{$node}",
                'files' => [['path' => self::Caddyfile, 'content' => ['blob' => ['content' => $live['content']]],
                    'from_sha256' => hash('sha256', self::withdrawn($withdrawal, $node, $live['content'])), 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
                'validators' => [['kind' => 'caddy', 'config' => self::Caddyfile, 'user' => 'caddy']],
                'units' => [['unit' => 'caddy.service', 'load' => 'reload']]];
        }
        $captured = $withdrawal->guard($node)['caddy_content'] ?? null;
        if (! is_string($captured) || hash('sha256', $captured) !== RouteDestroyEngineFlow::digest($withdrawal->guard($node), 'caddy')) {
            throw new LogicException("Node {$node} has no captured Caddyfile.");
        }

        return ['lock' => self::CaddyLock, 'recovery_dir' => self::Recovery."/operation-{$withdrawal->operationId}/caddyback-{$node}",
            'files' => [['path' => self::Caddyfile, 'content' => ['blob' => ['content' => $captured]], 'from_sha256' => hash('sha256', $withdrawal->caddy($node)),
                'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
            'validators' => [['kind' => 'caddy', 'config' => self::Caddyfile, 'user' => 'caddy']],
            'units' => [['unit' => 'caddy.service', 'load' => 'reload']]];
    }

    /**
     * One leaf folder gone with its content: the Caddy copy, or the account's copy in its home as the Node resolves it.
     *
     * @return array<string, mixed>
     */
    private static function leafInput(RouteWithdrawal $withdrawal, int $node, int $index, bool $home, EngineRun $run): array
    {
        $scope = $withdrawal->leaves($node)[$index] ?? throw new LogicException("No leaf {$index} on Node {$node}.");

        return ['state' => 'absent', 'recursive' => true, 'path' => $home ? self::identity($run, $node)['home']."/.orbit/certificates/{$scope}" : self::Certificates."/{$scope}"];
    }

    /** The read step an unlink step follows: `dnsunlink-0-records` → `dnsread-0-records`, `caddyunlink-3` → `caddyread-3`. */
    private static function readOf(string $step): string
    {
        return str_replace(['dnsunlink-', 'caddyunlink-'], ['dnsread-', 'caddyread-'], $step);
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
}
