<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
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
use Closure;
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

    private const string Read = 'read';

    private const string Check = 'check';

    private const string Stop = 'stop';

    private const string Delete = 'delete';

    private const string Volumes = 'volumes';

    private const string Rules = 'rules';

    private const string Plan = 'plan';

    private const string Inner = 'inner';

    private const string Relist = 'relist';

    private const string Verify = 'verify';

    private const string Discard = 'discard';

    /** The action name of the removal's Gateway checks, which never reach a Node. */
    private const string GatewayCheck = 'instance.destroy_check';

    /** The code of every refusal of the removal's own checks, as main's `instance.destroy` answered them. */
    public const string Incomplete = 'instance.removal_incomplete';

    /** Slots for the lists known only at run time: the container's own custom-volume disks, the spares and builder, the rules. */
    private const int DiskSlots = 4;

    private const int SpareSlots = 4;

    private const int RuleSlots = 16;

    /** The step that fails as main's stop did: `Stop the container`. */
    public const string StopStep = self::Stop;

    /** main's one step, on the predating action, which an Operation bound before this release still names (Engine::RetiredActions). */
    public const string LegacyRemove = 'instance.destroy';

    private const string Release = 'release';

    /** The actions main bound a clone's Route steps to, which an Operation bound before this release still names (Engine::RetiredActions). */
    public const string LegacyDns = 'dns.publish_records';

    public const string LegacyWithdraw = 'route.withdraw_site';

    public function __construct(private DevelopmentInstanceDestroyProjection $projection, private RouteDestroyEngineFlow $routes) {}

    public function steps(Operation $operation): array
    {
        $container = self::container($operation);
        $node = ValidatedData::integer($operation->node_id);
        $removal = self::removal($node, (string) ValidatedData::integer($container['instance_id']), isset($container['inner_volume']));
        $withdrawal = self::withdrawal($operation);
        if ($withdrawal === null) {
            return $removal([]);
        }
        // route.destroy's production gate, at admission and at the bind (both build the steps): a serving Node without an active
        // app-dev role, or a DNS Node without an active vpn role, sends the whole removal to Swamp before any write.
        RouteDestroyEngineFlow::development($withdrawal->nodes, $withdrawal->vpns());
        $steps = RouteWithdrawalSteps::steps($withdrawal, static fn (array $dns): array => []);
        $done = array_map(static fn (StepSpec $step): string => $step->name, array_filter($steps, static fn (StepSpec $step): bool => str_starts_with($step->name, 'sibling-')
            || str_starts_with($step->name, 'dns-')));
        $steps[] = new StepSpec(self::Release, 0, 'route.release', 'gateway', array_values($done), budgetMs: 30_000);

        return [...$steps, ...$removal([self::Release])];
    }

    /**
     * The container's removal, main's `instance.destroy` as catalogue primitives in its order: read and check the container, stop it
     * (also a frozen one), detach its own custom volumes, delete it; then list its volumes and its ufw rules, delete the inner volume
     * with its snapshots, the spares and the builder, the ACL and each rule; read the volumes back; then discard both engines' freeze
     * state and remove its Node files. The lists are known only at run time, so their deletions are bounded slots that `needed`
     * skips; a list longer than its slots fails `plan` before any of them.
     *
     * @return Closure(list<string>): list<StepSpec>
     */
    private static function removal(int $node, string $id, bool $inner): Closure
    {
        return static function (array $after) use ($node, $id, $inner): array {
            $on = static fn (string $name, string $action, array $after, array $features = [], ?string $target = null, int $budgetMs = 600_000): StepSpec => new StepSpec($name,
                $node, $action, $target ?? (string) $node, array_values($after), budgetMs: $budgetMs, resendMs: 15_000, features: array_values($features));
            $gateway = static fn (string $name, array $after): StepSpec => new StepSpec($name, 0, self::GatewayCheck, 'gateway', array_values($after), budgetMs: 30_000);
            $detach = array_map(static fn (int $i): string => "detach-{$i}", range(0, self::DiskSlots - 1));
            $spares = $inner ? array_map(static fn (int $i): string => "spare-{$i}", range(0, self::SpareSlots - 1)) : [];
            $rules = array_map(static fn (int $i): string => "rule-{$i}", range(0, self::RuleSlots - 1));
            $volumes = ['acl', ...($inner ? [self::Inner] : []), ...$spares];
            $files = array_keys(self::files($id));

            return [
                $on(self::Read, 'incus.instance.read', $after, ['incus.instance.read_expanded']),
                $gateway(self::Check, [self::Read]),
                $on(self::Stop, 'incus.instance.ensure', [self::Check], ['incus.instance.stop_frozen']),
                ...array_map(static fn (string $name): StepSpec => $on($name, 'incus.device.ensure', [self::Stop], ['incus.device.ensure_fenced']), $detach),
                $on(self::Delete, 'incus.instance.ensure', [self::Stop, ...$detach]),
                $on(self::Volumes, 'incus.volume.list', [self::Delete]),
                $on(self::Rules, 'ufw.rule.list', [self::Delete]),
                $gateway(self::Plan, [self::Volumes, self::Rules]),
                $on('acl', 'incus.acl.ensure', [self::Plan], ['incus.acl.ensure_fenced']),
                ...($inner ? [$on(self::Inner, 'incus.volume.ensure', [self::Plan], ['incus.volume.ensure_fenced', 'incus.volume.absent_snapshots'])] : []),
                ...array_map(static fn (string $name): StepSpec => $on($name, 'incus.volume.ensure', [self::Plan, ...($inner ? [self::Inner] : [])],
                    ['incus.volume.ensure_fenced', 'incus.volume.absent_snapshots']), $spares),
                ...array_map(static fn (string $name): StepSpec => $on($name, 'ufw.ensure_rule', [self::Plan], ['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced']), $rules),
                $on(self::Relist, 'incus.volume.list', $volumes),
                $gateway(self::Verify, [self::Relist, ...$rules]),
                $on(self::Discard, 'discard', [self::Verify], ['discard.fenced', 'discard.legacy'], $id),
                ...array_map(static fn (string $name): StepSpec => $on($name, 'file.ensure', [self::Discard]), $files),
            ];
        };
    }

    /**
     * The Node files main removes, by step: the mail activation folder, the mirror and its seed staging, the task base scratch, the
     * hibernation files, and the executor's emptied freeze-state folder, which `discard` keeps.
     *
     * @return array<string, string>
     */
    private static function files(string $id): array
    {
        $key = RuntimeHibernation::key((int) $id);

        return ['file-mail' => "/var/lib/orbit/instance-mail/instance-{$id}", 'file-mirror' => "/var/lib/orbit/instance-repositories/{$id}.git",
            'file-seeding' => "/var/lib/orbit/instance-repositories/{$id}.git.seeding", 'file-base' => "/var/tmp/orbit-task-base-{$id}",
            'file-asleep' => RuntimeHibernation::asleepPath($key), 'file-cold' => RuntimeHibernation::coldPath($key),
            'file-log' => RuntimeHibernation::accessLogPath($key), 'file-awake' => RuntimeHibernation::awakePath($key),
            'file-power' => "/var/lib/orbit/executor/power/{$id}"];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $container = self::container($operation);
        $project = ValidatedData::string($container['project']);
        $name = ValidatedData::string($container['name']);
        $pool = ValidatedData::string($container['pool']);
        [$kind, $slot] = explode('-', $step, 2) + [1 => ''];
        $volume = static fn (string $volume): array => ['project' => $project, 'pool' => $pool, 'name' => $volume, 'state' => 'absent',
            'timeout_ms' => 300_000, 'with_snapshots' => true];
        $files = self::files((string) $operation->target_id);

        return match (true) {
            $step === self::Read => ['project' => $project, 'name' => $name, 'timeout_seconds' => 30, 'expanded' => true],
            $step === self::Stop => ['project' => $project, 'name' => $name, 'state' => 'stopped', 'force' => true, 'timeout_seconds' => 300],
            $step === self::Delete => ['project' => $project, 'name' => $name, 'state' => 'absent', 'timeout_seconds' => 300,
                ...(self::read($run)['ephemeral'] ?? false ? ['force' => true] : [])],
            $kind === 'detach' => ['project' => $project, 'instance' => $name, 'device' => self::disks($run)[(int) $slot]['key'], 'state' => 'absent', 'timeout_ms' => 60_000],
            in_array($step, [self::Volumes, self::Relist], true) => ['project' => $project, 'pool' => $pool, 'timeout_ms' => 30_000],
            $step === self::Rules => ['comment_prefix' => ValidatedData::string($container['firewall_prefix'])],
            $step === 'acl' => ['project' => 'default', 'name' => ValidatedData::string($container['acl']), 'state' => 'absent', 'timeout_ms' => 60_000],
            $step === self::Inner => $volume(ValidatedData::string($container['inner_volume'])),
            $kind === 'spare' => $volume(self::spares($operation, $run)[(int) $slot]),
            $kind === 'rule' => [...self::rules($run)[(int) $slot], 'ensure' => 'absent'],
            $step === self::Discard => ['legacy' => true],
            isset($files[$step]) => ['state' => 'absent', 'path' => $files[$step], 'recursive' => true],
            default => RouteWithdrawalSteps::input(self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal."), $step, $run),
        };
    }

    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        [$kind, $slot] = explode('-', $step, 2) + [1 => ''];
        $read = static fn (): array => self::read($run);

        return match (true) {
            // Main stops only a container that is there and not Stopped; an ephemeral one goes with the forced delete, as its stop would.
            $step === self::Stop => ($read()['state'] ?? null) === 'present' && $read()['status'] !== 'Stopped' && $read()['ephemeral'] !== true,
            $kind === 'detach' => ($read()['state'] ?? null) === 'present' && count(self::disks($run)) > (int) $slot,
            $step === self::Delete => ($read()['state'] ?? null) === 'present',
            $kind === 'spare' => count(self::spares($operation, $run)) > (int) $slot,
            $kind === 'rule' => count(self::rules($run)) > (int) $slot,
            str_starts_with($step, 'file-') || in_array($step, [self::Read, self::Volumes, self::Rules, self::Relist, self::Discard, self::Inner, 'acl', self::Release], true) => true,
            default => RouteWithdrawalSteps::needed(self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal."), $step, $run),
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        if (in_array($step, [self::Check, self::Plan, self::Verify], true)) {
            return self::check($operation, $step, $run);
        }
        [$kind] = explode('-', $step, 2);
        $withdrawal = self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal.");

        return match ($kind) {
            'sibling' => $this->routes->probeSibling((int) explode('-', $step, 2)[1], $withdrawal->domains),
            self::Release => self::release($operation),
            default => RouteWithdrawalSteps::local($withdrawal, $step, $run),
        };
    }

    /**
     * Main's refusals before and after the deletions, each `instance.removal_incomplete`: `check` refuses a container that is not
     * one on the admitted pool, and a custom volume a profile attaches (main's delete leaves the profile; the primitive never edits
     * one); `plan` refuses a rule the list cannot address (main deletes it by its text) and a list longer than its slots; `verify`
     * refuses the container's or an owned volume that is still listed.
     */
    private static function check(Operation $operation, string $step, EngineRun $run): string
    {
        $refuse = static fn (string $why): never => throw new EngineStepRefusal(self::Incomplete, $why);
        $container = self::container($operation);
        if ($step === self::Check) {
            $read = self::read($run);
            if (($read['state'] ?? null) === 'present') {
                $disks = RouteExecutionProof::objects($read['disks'] ?? null);
                $root = array_values(array_filter($disks, static fn (array $disk): bool => $disk['key'] === 'root'));
                if ($read['type'] !== 'container' || ($root[0]['pool'] ?? null) !== $container['pool']) {
                    $refuse('the admitted name is not a container on the admitted pool');
                }
                if (array_any($disks, static fn (array $disk): bool => $disk['origin'] === 'profile' && $disk['pool'] !== null && $disk['source'] !== null)
                    || count(self::disks($run)) > self::DiskSlots) {
                    $refuse('a custom volume the removal cannot detach is attached');
                }
            }

            return 'checked';
        }
        if ($step === self::Plan) {
            $rules = self::listed($run, self::Rules, 'rules');
            if (array_any($rules, static fn (array $rule): bool => ($rule['unaddressable'] ?? false) === true) || count($rules) > self::RuleSlots) {
                $refuse('an owned firewall rule cannot be deleted by its tuple');
            }
            if (count(self::spares($operation, $run)) > self::SpareSlots) {
                $refuse('more owned spare volumes than the removal deletes');
            }

            return 'planned';
        }
        $owned = self::ownedVolume($container);
        foreach (self::listed($run, self::Relist, 'volumes') as $volume) {
            $volume = ['type' => ValidatedData::string($volume['type'] ?? null), 'name' => ValidatedData::string($volume['name'] ?? null)];
            if (($volume['type'] === 'container' && $volume['name'] === $container['name']) || ($volume['type'] === 'custom' && $owned($volume['name']))) {
                $refuse('an owned Incus resource still exists');
            }
        }

        return 'verified';
    }

    /** @return array<string, mixed> */
    private static function read(EngineRun $run): array
    {
        return ValidatedData::object(json_decode($run->output(self::Read) ?? '{}', true, 16, JSON_THROW_ON_ERROR));
    }

    /**
     * The container's own custom-volume disks, which its delete would otherwise refuse on.
     *
     * @return list<array<string, mixed>>
     */
    private static function disks(EngineRun $run): array
    {
        $read = self::read($run);

        return array_values(array_filter(RouteExecutionProof::objects($read['disks'] ?? []), static fn (array $disk): bool => $disk['origin'] === 'instance'
            && $disk['pool'] !== null && $disk['source'] !== null));
    }

    /** @return list<array<string, mixed>> */
    private static function listed(EngineRun $run, string $step, string $field): array
    {
        $answer = ValidatedData::object(json_decode($run->output($step) ?? '{}', true, 16, JSON_THROW_ON_ERROR));

        return RouteExecutionProof::objects($answer[$field] ?? []);
    }

    /** @return list<array<string, mixed>> */
    private static function rules(EngineRun $run): array
    {
        return self::listed($run, self::Rules, 'rules');
    }

    /**
     * The spares and the builder of the inner volume the list holds, by main's pattern; never the inner volume itself.
     *
     * @return list<string>
     */
    private static function spares(Operation $operation, EngineRun $run): array
    {
        $container = self::container($operation);
        if (! isset($container['inner_volume'])) {
            return [];
        }
        $owned = self::ownedVolume($container);

        return array_values(array_filter(array_map(static fn (array $volume): string => $volume['type'] === 'custom' ? ValidatedData::string($volume['name']) : '',
            self::listed($run, self::Volumes, 'volumes')), static fn (string $name): bool => $name !== '' && $name !== $container['inner_volume'] && $owned($name)));
    }

    /**
     * Main's owned custom volumes: the inner volume, its builder and its spares (`Input::owned_volume` of the deleted action).
     *
     * @param  array<string, mixed>  $container
     * @return Closure(string): bool
     */
    private static function ownedVolume(array $container): Closure
    {
        $inner = $container['inner_volume'] ?? null;

        return static fn (string $name): bool => is_string($inner) && ($name === $inner || $name === 'build-'.$inner
            || preg_match('/\Aspare-'.preg_quote($inner, '/').'-(seed-)?[0-9a-f]+\z/', $name) === 1);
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
