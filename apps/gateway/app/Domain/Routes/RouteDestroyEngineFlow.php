<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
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
 * `route:destroy` on the state machine (ADR 0271; docs/cli/route/engine/destroy.mmd): the withdrawal plan the Gateway admitted
 * (`route_lifecycle.plan`, NativeRouteRemovalSteps) and the digests of the files it was rendered from (`route_guards`), as a
 * [RouteWithdrawal] composed of host primitives ([RouteWithdrawalSteps]), with a `grace` between the DNS and the Caddyfile steps:
 * the Gateway waits 31 s from the last DNS receipt, so resolvers that honour the TTL stop asking first ([EngineWait]).
 *
 * `--offline`,
 * a replacement, LAN rules, the Ingress edge, any URL write, a production placement, access rows, and leaf folders or pools (the
 * account's home and group come from `account.read`, agent 0.37.0) start on Swamp ([EngineUnsupported]). Each step maps onto the
 * Swamp chart step it is part of, so the projection records the same `failed_step` and that step's error code.
 */
final readonly class RouteDestroyEngineFlow implements EngineDefinition, EngineSkip, EngineWait
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        'route.destroy' => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        // The withdrawal steps (RouteWithdrawalSteps).
        'file.ensure' => 'applied',
        'config.apply' => 'applied',
        'http.probe' => 'applied',
        'file.read' => 'output',
        'account.read' => 'output',
    ];

    public const string Kind = 'route.destroy';

    /** The executor's code for a pool that failed its test or reload, which the Swamp chart's pool step reports. */
    public const string PoolFailed = 'route.pool_failed';

    /** The DNS grace: the records' TTL of 30 s and one more second. */
    public const int GraceMs = 31_000;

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
        $withdrawal = self::withdrawal($operation);
        if ($withdrawal->nodes === []) {
            throw new EngineUnsupported('A removal without a serving Node runs on Swamp.');
        }
        self::development($withdrawal->nodes, $withdrawal->vpns());
        // The hold the bind takes (holdNodes) covers every Node the flow reads or writes, the DNS-only VPN Nodes too.
        if (array_diff([...$withdrawal->nodes, ...$withdrawal->vpns()], RouteWriteNodes::of($operation->input ?? [])) !== []) {
            throw new EngineUnsupported('A Node outside the Route write\'s Nodes runs on Swamp.');
        }

        return RouteWithdrawalSteps::steps($withdrawal, static fn (array $dns): array => $dns === [] ? []
            : [new StepSpec('grace', 0, 'route.dns_grace', 'gateway', $dns, budgetMs: 60_000)]);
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
        return RouteWithdrawalSteps::input(self::withdrawal($operation), $step, $run);
    }

    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        return RouteWithdrawalSteps::needed(self::withdrawal($operation), $step, $run);
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        [$kind] = explode('-', $step, 2);

        return match ($kind) {
            'grace' => self::grace($run),
            'sibling' => $this->probeSibling((int) explode('-', $step, 2)[1], self::domains($operation)),
            default => RouteWithdrawalSteps::local(self::withdrawal($operation), $step, $run),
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
     * A TLS handshake with another private Route the Node still serves, by its WireGuard address and the Orbit root alone.
     * Nothing to probe when the Node serves no other Route.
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
     * The removal plan as a [RouteWithdrawal]: its DNS rows, the Nodes that leave the Route (a Node can appear twice: once for its
     * sites, once for its leaves), their Caddyfiles, pools and leaves without it, and their accounts.
     */
    private static function withdrawal(Operation $operation): RouteWithdrawal
    {
        $plan = self::plan($operation);
        $mine = static fn (mixed $rows, int $node): array => array_values(array_filter(RouteExecutionProof::objects($rows),
            static fn (array $row): bool => ValidatedData::integer($row['node_id']) === $node));
        $nodes = array_values(array_unique(ValidatedData::integerList($plan['retire_nodes'])));
        $pools = ValidatedData::object($plan['pools']);
        $accounts = $caddy = $shared = $leaves = [];
        foreach ($nodes as $node) {
            $accounts[$node] = ValidatedData::object(is_array($plan['nodes'] ?? null) ? ($plan['nodes'][$node] ?? []) : [])['account'] ?? null;
            $rendered = $mine(ValidatedData::object($plan['retire'])['caddy'] ?? [], $node);
            if ($rendered !== []) {
                $caddy[$node] = ValidatedData::string(end($rendered)['content']);
            }
            $shared[$node] = array_map(static fn (array $pool): array => ['version' => ValidatedData::string($pool['version']),
                'user' => is_string($pool['user']) ? $pool['user'] : null,
                'content' => ValidatedData::string(ValidatedData::object(ValidatedData::object($pool['content'])['blob'])['content'])],
                RouteEngineFlow::pools($mine($pools['php_files'] ?? [], $node), $mine($pools['php_tests'] ?? [], $node), $mine($pools['php_reloads'] ?? [], $node)));
            foreach ($mine($plan['cleanup'], $node) as $row) {
                $leaf = ValidatedData::object($row['leaf']);
                $leaves[$node][] = ['scope' => ValidatedData::string($leaf['scope']), 'user' => ValidatedData::string($leaf['user'])];
            }
        }
        $dns = array_map(static fn (array $row): array => ['node' => ValidatedData::integer($row['node_id']),
            'records' => ValidatedData::string($row['records']), 'catalog' => ValidatedData::string($row['catalog'])], RouteExecutionProof::objects($plan['dns']));
        $guards = is_array($operation->input['route_guards'] ?? null) ? $operation->input['route_guards'] : [];

        return new RouteWithdrawal($operation->id, self::domains($operation), $dns, $nodes, $caddy, $shared, $leaves, $accounts, $guards);
    }

    /**
     * Each Node with work is a development Node: an app-dev Node serves the Route, a VPN Node answers its names. Anything else
     * runs on Swamp (ORB-6337).
     *
     * @param  list<int>  $serving
     * @param  list<int>  $vpns
     */
    public static function development(array $serving, array $vpns): void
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
