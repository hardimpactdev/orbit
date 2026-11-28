<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteWithdrawal;
use App\Domain\Routes\RouteWithdrawalSteps;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;
use LogicException;
use Throwable;

/**
 * `instance:destroy --force` of a development clone on the state machine (docs/cli/instance/container/destroy-engine.mmd). A clone
 * that owns private Routes withdraws them first, with engine route.destroy's composition of host primitives ([RouteWithdrawalSteps])
 * and no DNS grace (a destroyed name has no new target): the `dns-<i>` steps move each VPN Node's answers, the `withdraw-<node>`
 * steps take the sites, pools and leaves off the clone's Node, `sibling-<node>` checks another Route there still answers, and
 * `release` records the withdrawal on the removal and frees the Route Nodes, as the Swamp run's release step does. Then `remove`
 * deletes the container.
 */
final readonly class InstanceDestroyEngineFlow implements EngineDefinition, EngineSkip
{
    public const string Kind = 'instance.destroy';

    private const string Remove = 'remove';

    private const string Release = 'release';

    /** The actions main bound a clone's Route steps to, which an Operation bound before this release still names. */
    private const string LegacyDns = 'dns.publish_records';

    private const string LegacyWithdraw = 'route.withdraw_site';

    public function __construct(private DevelopmentInstanceDestroyProjection $projection, private RouteDestroyEngineFlow $routes) {}

    public function steps(Operation $operation): array
    {
        $container = self::container($operation);
        $remove = static fn (array $after): StepSpec => new StepSpec(self::Remove, ValidatedData::integer($operation->node_id), self::Kind,
            (string) ValidatedData::integer($container['instance_id']), ValidatedData::stringList($after), budgetMs: 600_000, resendMs: 15_000);
        $withdrawal = self::withdrawal($operation);
        if ($withdrawal === null) {
            return [$remove([])];
        }
        // route.destroy's production gate, at admission and at the bind (both build the steps): a serving Node without an active
        // app-dev role, or a DNS Node without an active vpn role, sends the whole removal to Swamp before any write.
        RouteDestroyEngineFlow::development($withdrawal->nodes, $withdrawal->vpns());
        $steps = RouteWithdrawalSteps::steps($withdrawal, static fn (array $dns): array => []);
        $done = array_map(static fn (StepSpec $step): string => $step->name, array_filter($steps, static fn (StepSpec $step): bool => str_starts_with($step->name, 'sibling-')
            || str_starts_with($step->name, 'dns-')));
        $steps[] = new StepSpec(self::Release, 0, 'route.release', 'gateway', array_values($done), budgetMs: 30_000);
        $steps[] = $remove([self::Release]);

        return $steps;
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        if ($step === self::Remove) {
            return Arr::only(self::container($operation), ['project', 'name', 'pool', 'acl', 'inner_volume']);
        }

        // An Operation bound before the composed withdrawal keeps its `dns-<node>` and `withdraw-<node>` steps on the actions it bound
        // them to; a resend must carry the same input, so it resumes as main ran it ([legacyInput]).
        $action = ($run->steps[$step] ?? null)?->action;
        if (in_array($action, [self::LegacyDns, self::LegacyWithdraw], true)) {
            return self::legacyInput($operation, $step, $action);
        }

        return RouteWithdrawalSteps::input(self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal."), $step, $run);
    }

    /**
     * The input main sent for a step bound before the composed withdrawal: `dns-<node>`, the guarded `dns.publish_records` from the
     * admitted render (`route_engine`), and `withdraw-<node>`, `route.withdraw_site` with the sites, pools and leaves.
     *
     * @return array<string, mixed>
     */
    private static function legacyInput(Operation $operation, string $step, string $action): array
    {
        $input = $operation->input;
        $node = (int) explode('-', $step, 2)[1];
        $engine = is_array($input['route_engine'] ?? null) ? $input['route_engine'] : [];
        $row = ValidatedData::object($engine[$node] ?? null);
        if ($action === self::LegacyDns) {
            $dns = ValidatedData::object($row['dns'] ?? null);
            $file = static fn (string $name): array => ['blob' => ['content' => ValidatedData::string(ValidatedData::object($dns[$name])['content'])],
                'from_sha256' => RouteDestroyEngineFlow::digest(['digest' => ValidatedData::object($dns[$name])['from_sha256']], 'digest')];

            return ['records' => $file('records'), 'catalog' => $file('catalog')];
        }
        $mutations = ValidatedData::object(ValidatedData::object($input['native_destroy'] ?? [])['route_mutations'] ?? []);
        $forward = ValidatedData::object($mutations['forward'] ?? []);
        $account = null;
        foreach (RouteExecutionProof::objects($forward['publications'] ?? []) as $publication) {
            $account = ValidatedData::integer($publication['node_id']) === $node ? ValidatedData::string($publication['user']) : $account;
        }
        $leaves = array_values(array_unique(array_map(static fn (array $leaf): string => ValidatedData::string($leaf['scope']),
            array_filter(RouteExecutionProof::objects($forward['cleanup'] ?? []), static fn (array $leaf): bool => ValidatedData::integer($leaf['node_id']) === $node))));
        $domains = array_map(static fn (array $route): string => ValidatedData::string($route['domain']),
            RouteExecutionProof::objects(ValidatedData::object($mutations['restore'] ?? [])['routes'] ?? []));
        $caddy = ValidatedData::object($row['caddy']);

        return ['account' => $account ?? throw new LogicException("Node {$node} has no account."), 'domains' => $domains, 'leaves' => $leaves,
            'php' => array_map(static fn (array $pool): array => ['version' => ValidatedData::string($pool['version']), 'user' => null,
                'content' => ['blob' => ['content' => ValidatedData::string($pool['content'])]],
                'from' => ['blob' => ['content' => ValidatedData::string($pool['from'] ?? '')]]], RouteExecutionProof::objects($row['pools'] ?? [])),
            'caddy' => ['from_sha256' => RouteDestroyEngineFlow::digest($caddy, 'from_sha256'), 'content' => ['blob' => ['content' => ValidatedData::string($caddy['content'])]]]];
    }

    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        return in_array($step, [self::Remove, self::Release], true) || RouteWithdrawalSteps::needed(self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal."), $step, $run);
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        [$kind] = explode('-', $step, 2);
        $withdrawal = self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal.");

        return match ($kind) {
            'sibling' => $this->routes->probeSibling((int) explode('-', $step, 2)[1], $withdrawal->domains),
            self::Release => self::release($operation),
            default => RouteWithdrawalSteps::local($withdrawal, $step, $run),
        };
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $this->projection->applyEngine($operation, $run);
    }

    /** @return array<string, mixed> */
    private static function container(Operation $operation): array
    {
        $input = $operation->input;
        $container = ValidatedData::object($input['container_destroy'] ?? []);
        $plan = ValidatedData::object($input['direct_destroy'] ?? []);
        $runtime = ValidatedData::object($plan['runtime'] ?? []);
        $database = ValidatedData::object($plan['database'] ?? []);
        $teardown = $plan['teardown'] ?? null;
        $members = InstanceLifecycleInput::members($input);
        $id = $operation->target_id;
        $name = 'instance-'.$id;
        $cloneSource = $container['clone_source_instance_id'] ?? null;

        if ($operation->target_type !== 'instance' || $id < 1 || ($input['instance_id'] ?? null) !== $id || ($operation->node_id ?? 0) < 1
            || ($input['node_id'] ?? null) !== $operation->node_id || ($plan['node_id'] ?? null) !== $operation->node_id
            || ($input['environment'] ?? null) !== 'development' || ($input['force'] ?? false) !== true
            || ($input['name'] ?? DefaultInstanceName::Name) === DefaultInstanceName::Name
            || ! is_int($cloneSource) || $cloneSource < 1 || $cloneSource === $id
            || isset($input['after_operation_id']) || isset($container['ci_hold'])
            || count($members) !== 1 || ($members[0]['instance_id'] ?? null) !== $id
            || ! is_array($input['additional_route_ids'] ?? null) || ($plan['routes'] ?? null) !== []
            || ($members[0]['run_teardown'] ?? null) !== false || ! is_array($teardown) || count($teardown) !== 1 || ! is_array($teardown[0] ?? null)
            || ($teardown[0]['instance_id'] ?? null) !== $id || ($teardown[0]['steps'] ?? null) !== []
            || ($runtime['processes'] ?? null) !== [] || ($runtime['schedules'] ?? null) !== []
            || ($database['connection_ids'] ?? null) !== [] || ($database['servers'] ?? null) !== [] || ($database['sqlite'] ?? null) !== []) {
            throw new EngineUnsupported('Only a forced development clone removal without other teardown runs on the engine.');
        }

        if (($container['instance_id'] ?? null) !== $id || ($container['name'] ?? null) !== $name || ($container['acl'] ?? null) !== $name
            || ! in_array($container['project'] ?? null, [InstanceHostIntent::Project, InstancePlacement::NestedProject], true)
            || ($container['pool'] ?? null) !== InstanceHostIntent::Pool
            || ($container['mirror'] ?? null) !== "/var/lib/orbit/instance-repositories/{$id}.git"
            || ($container['firewall_prefix'] ?? null) !== "orbit:instance-{$id}-"
            || ($container['asleep_marker'] ?? null) !== RuntimeHibernation::asleepPath(RuntimeHibernation::key($id))
            || (array_key_exists('inner_volume', $container) && $container['inner_volume'] !== NestedFleetInnerVolume::name($name))) {
            throw new EngineUnsupported('The saved clone identity is outside the signed removal contract.');
        }

        return $container;
    }

    /**
     * The clone's Route withdrawal, or null when it owns no Route or a retry already withdrew it. Only private development Routes
     * whose whole after-state the admission rendered (`route_engine`, RouteFileGuards::withdrawal) and whose files it captured
     * (`route_guards`, RouteFileGuards::capture) run here; LAN rules, the Ingress edge or a PHP version whose pool empties throw
     * [EngineUnsupported].
     */
    private static function withdrawal(Operation $operation): ?RouteWithdrawal
    {
        $input = $operation->input;
        $members = InstanceLifecycleInput::members($input);
        if (($input['route_withdrawn'] ?? false) === true || (! isset($members[0]['route_id']) && ($input['additional_route_ids'] ?? []) === [])) {
            return null;
        }
        // Whole files rendered at admission are only safe while no other Route write shares the Nodes: a removal holding a shared
        // slot (taken before its engine plan existed) runs on Swamp, which merges its own sections.
        if (DB::table('route_withdrawal_holds')->where('operation_id', $operation->id)->exists()) {
            throw new EngineUnsupported('A removal that shares its Route Nodes runs on Swamp.');
        }
        // A removal that waited for its Nodes was planned before the write it waited for changed them: Swamp merges from the live files.
        if (isset($operation->state['hold_nodes'])) {
            throw new EngineUnsupported('A removal promoted after waiting for its Route Nodes runs on Swamp.');
        }
        $engine = $input['route_engine'] ?? null;
        $mutations = ValidatedData::object(ValidatedData::object($input['native_destroy'] ?? [])['route_mutations'] ?? []);
        $forward = ValidatedData::object($mutations['forward'] ?? []);
        // The withdrawn Routes are the capture's previous state, as the Swamp run's withdraw guard reads them.
        $routes = RouteExecutionProof::objects(ValidatedData::object($mutations['restore'] ?? [])['routes'] ?? []);
        if (! is_array($engine) || $engine === []) {
            throw new EngineUnsupported('A Route withdrawal without its rendered after-state runs on Swamp.');
        }
        foreach (['lan', 'ingress'] as $list) {
            if (($forward[$list] ?? []) !== []) {
                throw new EngineUnsupported("A Route withdrawal with {$list} runs on Swamp.");
            }
        }
        foreach (['retire_lan', 'retire_ingress'] as $list) {
            foreach (RouteExecutionProof::objects($forward[$list] ?? []) as $row) {
                if (RouteExecutionProof::objects($row['rules'] ?? []) !== []) {
                    throw new EngineUnsupported("A Route withdrawal with {$list} runs on Swamp.");
                }
            }
        }
        $domains = [];
        $ids = array_map(static fn (array $route): int => ValidatedData::integer($route['route_id']), $routes);
        if (Route::query()->whereKey($ids)->where('publication', '!=', RoutePublication::Private)->exists()) {
            throw new EngineUnsupported('A public Route\'s withdrawal runs on Swamp.');
        }
        foreach ($routes as $route) {
            $domain = ValidatedData::string($route['domain']);
            $domains[] = preg_match(RouteEngineFlow::Domain, $domain) === 1 ? $domain : throw new EngineUnsupported('A domain outside the executor\'s shape runs on Swamp.');
        }
        $accounts = $leaves = [];
        foreach (RouteExecutionProof::objects($forward['publications'] ?? []) as $publication) {
            $accounts[ValidatedData::integer($publication['node_id'])] = ValidatedData::string($publication['user']);
        }
        foreach (RouteExecutionProof::objects($forward['cleanup'] ?? []) as $leaf) {
            $leaves[ValidatedData::integer($leaf['node_id'])][] = ['scope' => ValidatedData::string($leaf['scope']), 'user' => null];
        }
        $nodes = $serving = [];
        foreach ($engine as $node => $row) {
            $row = ValidatedData::object($row);
            if (($row['pool_removed'] ?? false) === true) {
                throw new EngineUnsupported('A PHP version whose pool empties runs on Swamp.');
            }
            $nodes[(int) $node] = $row;
            if (isset($row['caddy']) && (($row['pools'] ?? []) !== [] || isset($leaves[(int) $node]) || ValidatedData::object($row['caddy'])['from_sha256'] !== hash('sha256', ValidatedData::string(ValidatedData::object($row['caddy'])['content'])))) {
                $serving[] = (int) $node;
            }
        }
        ksort($nodes);
        sort($serving);
        // Every Route is served by the clone's own Node, and every Node whose whole files the run replaces, the DNS Nodes too, is held
        // by this removal alone for its run.
        $held = RoutePublicationHolds::nodes($operation);
        if ($serving !== [] && $serving !== [ValidatedData::integer($operation->node_id)] || array_diff(array_keys($nodes), $held) !== []) {
            throw new EngineUnsupported('A Route served by another Node, or a replaced file on a Node this removal does not hold, runs on Swamp.');
        }
        if ($domains === [] || array_diff(array_keys($leaves), $serving) !== []) {
            throw new EngineUnsupported('A Route withdrawal outside the rendered Nodes runs on Swamp.');
        }

        $dns = $caddy = $pools = [];
        foreach ($nodes as $node => $row) {
            if (isset($row['dns'])) {
                $files = ValidatedData::object($row['dns']);
                $dns[] = ['node' => $node, 'records' => ValidatedData::string(ValidatedData::object($files['records'])['content']),
                    'catalog' => ValidatedData::string(ValidatedData::object($files['catalog'])['content'])];
            }
        }
        foreach ($serving as $node) {
            $caddy[$node] = ValidatedData::string(ValidatedData::object($nodes[$node]['caddy'])['content']);
            $pools[$node] = array_map(static fn (array $pool): array => ['version' => ValidatedData::string($pool['version']), 'user' => null,
                'content' => ValidatedData::string($pool['content'])], RouteExecutionProof::objects($nodes[$node]['pools'] ?? []));
        }
        $guards = is_array($input['route_guards'] ?? null) ? $input['route_guards'] : [];

        return new RouteWithdrawal($operation->id, $domains, $dns, $serving, $caddy, $pools, $leaves, $accounts, $guards);
    }

    /**
     * Records the withdrawal on the removal and frees the Route Nodes, as the Swamp run's release step does: a refused release never
     * fails the removal (the Operation's end frees the hold then), and its line says whether it happened, which the result carries.
     */
    private static function release(Operation $operation): string
    {
        try {
            $released = DB::transaction(static function () use ($operation): bool {
                $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                app(InstanceDestroyRouteWithdrawal::class)->record($locked);

                return app(RoutePublicationHolds::class)->releaseWithdrawn($locked);
            });
        } catch (Throwable $exception) {
            report($exception);
            $released = false;
        }

        // Released only when a hold row was actually freed; the Instance's own Operation lock stays until the removal ends.
        return json_encode(['route_hold_released' => $released, 'http_status' => $released ? '200' : '000'], JSON_THROW_ON_ERROR);
    }
}
