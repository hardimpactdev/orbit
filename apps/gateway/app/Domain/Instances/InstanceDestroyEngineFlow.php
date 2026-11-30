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
 * that owns private Routes withdraws them before the container changes, with engine route.destroy's composition of host primitives ([RouteWithdrawalSteps])
 * and no DNS grace (a destroyed name has no new target): the `dns-<i>` steps move each VPN Node's answers, the `withdraw-<node>`
 * steps take the sites, pools and leaves off the clone's Node, `sibling-<node>` checks another Route there still answers, and
 * `release` records the withdrawal on the removal and frees the Route Nodes, as the Swamp run's release step does. The removal's
 * read and list checks run before the withdrawal, so a refused list changes nothing; its changes run after `release`.
 */
final readonly class InstanceDestroyEngineFlow implements EngineDefinition, EngineSkip
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        self::Kind => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The actions this kind no longer sends, with the code a step bound to one ends with (`Engine::retire`). */
    public const array RetiredActions = [self::LegacyDns => 'route.withdrawal_failed', self::LegacyWithdraw => 'route.withdrawal_failed',
        self::LegacyRemove => self::Incomplete];

    /** A retired step the old release published keeps its fence until its own receipt or its drain (`Engine::retire`). */
    public const bool DrainsRetired = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        // A retired step that was published before its release settles on its own receipt (`DrainsRetired`).
        'instance.destroy' => 'done',
        'dns.publish_records' => 'applied',
        'route.withdraw_site' => 'applied',
        // The Incus reads (ADR 0271 N3) answer the instance or `absent`, and a pool's volumes, as output.
        'incus.instance.read' => 'output',
        'incus.volume.list' => 'output',
        // The Incus writes, the ufw rule and the file removals answer their changes; the rule list its rules.
        'incus.instance.ensure' => 'applied',
        'incus.device.ensure' => 'applied',
        'incus.volume.ensure' => 'applied',
        'incus.acl.ensure' => 'applied',
        'ufw.ensure_rule' => 'applied',
        'ufw.rule.list' => 'output',
        'file.ensure' => 'applied',
    ];

    public const string Kind = 'instance.destroy';

    private const string Read = 'read';

    private const string Check = 'check';

    private const string Stop = 'stop';

    private const string Delete = 'delete';

    private const string Volumes = 'volumes';

    private const string Rules = 'rules';

    private const string Plan = 'plan';

    private const string Guard = 'guard';

    private const string Build = 'build';

    private const string RulePlan = 'ruleplan';

    /** main's one step, on the deleted `instance.destroy` action, which only an Operation bound before this release names. */
    private const string LegacyStep = 'remove';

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

    /** main's one step, on the predating action, which an Operation bound before this release still names (`RetiredActions`). */
    public const string LegacyRemove = 'instance.destroy';

    private const string Release = 'release';

    /** The actions main bound a clone's Route steps to, which an Operation bound before this release still names (`RetiredActions`). */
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
            return $removal([], null);
        }
        // route.destroy's production gate, at admission and at the bind (both build the steps): a serving Node without an active
        // app-dev role, or a DNS Node without an active vpn role, sends the whole removal to Swamp before any write.
        RouteDestroyEngineFlow::development($withdrawal->nodes, $withdrawal->vpns());
        $steps = RouteWithdrawalSteps::steps($withdrawal, static fn (array $dns): array => []);
        $done = array_map(static fn (StepSpec $step): string => $step->name, array_filter($steps, static fn (StepSpec $step): bool => str_starts_with($step->name, 'sibling-')
            || str_starts_with($step->name, 'dns-')));
        $steps[] = new StepSpec(self::Release, 0, 'route.release', 'gateway', array_values($done), budgetMs: 30_000);

        return $removal($steps, self::Release);
    }

    /**
     * The container's removal, main's `instance.destroy` as catalogue primitives in its order, one step after another, so a failure
     * leaves in place what main's left: read and check the container, stop it (also a frozen one), refuse a protected one as its
     * delete did, detach its own custom volumes, delete it; delete the inner volume with its snapshots, its builder and its spares;
     * the ACL; read the container's volume back; delete its ufw rules; discard both engines' freeze state; remove its Node files.
     *
     * The spare and rule lists are known only at run time, so their deletions are bounded slots that `needed` skips. Both lists are
     * read, and checked by `plan` and `ruleplan`, right after `check` and before `stop`: every refusal a list can make (an
     * unaddressable rule, more rules or spares than the slots) comes before the first change, and the Instance stays as it was. The
     * deletions keep main's place and read the early lists. Nothing between adds or changes an owned rule or spare: the Gateway
     * writes the `orbit:instance-<id>-` rules only in an Operation on this Instance, which its removal fences from admission to its
     * end; and `spare-inner-<id>-` volumes are made only for a copy whose seed is this Instance's inner volume, and a clone is never
     * a copy's seed.
     *
     * A clone's Route withdrawal (`$between`, ending at `$resume`) runs after these checks and before `stop`: its first steps wait
     * for `ruleplan`, so a refused list sends no write of the whole destroy and the Route stays published.
     *
     * @return Closure(list<StepSpec>, ?string): list<StepSpec>
     */
    private static function removal(int $node, string $id, bool $inner): Closure
    {
        return static function (array $between, ?string $resume) use ($node, $id, $inner): array {
            $chain = [];
            $last = [];
            $on = static function (string $name, string $action, array $features = [], ?string $target = null) use ($node, &$last, &$chain): void {
                $chain[] = new StepSpec($name, $node, $action, $target ?? (string) $node, $last, budgetMs: 600_000, resendMs: 15_000,
                    features: array_values($features));
                $last = [$name];
            };
            $gateway = static function (string $name) use (&$last, &$chain): void {
                $chain[] = new StepSpec($name, 0, self::GatewayCheck, 'gateway', $last, budgetMs: 30_000);
                $last = [$name];
            };
            $volume = ['incus.volume.ensure_fenced', 'incus.volume.absent_snapshots'];
            $on(self::Read, 'incus.instance.read', ['incus.instance.read_expanded']);
            $gateway(self::Check);
            // The lists the deletions read, and their checks, before the first change, so a refused list changes nothing.
            if ($inner) {
                $on(self::Volumes, 'incus.volume.list');
                $gateway(self::Plan);
            }
            $on(self::Rules, 'ufw.rule.list');
            $gateway(self::RulePlan);
            foreach ($between as $step) {
                $chain[] = $step->after !== [] ? $step : new StepSpec($step->name, $step->node, $step->action, $step->target, $last, $step->budgetMs, $step->resendMs,
                    $step->onFailure, $step->optional, $step->features, $step->success);
            }
            $last = $resume === null ? $last : [$resume];
            $on(self::Stop, 'incus.instance.ensure', ['incus.instance.stop_frozen']);
            $gateway(self::Guard);
            foreach (range(0, self::DiskSlots - 1) as $i) {
                $on("detach-{$i}", 'incus.device.ensure', ['incus.device.ensure_fenced']);
            }
            $on(self::Delete, 'incus.instance.ensure');
            if ($inner) {
                $on(self::Inner, 'incus.volume.ensure', $volume);
                $on(self::Build, 'incus.volume.ensure', $volume);
                foreach (range(0, self::SpareSlots - 1) as $i) {
                    $on("spare-{$i}", 'incus.volume.ensure', $volume);
                }
            }
            $on('acl', 'incus.acl.ensure', ['incus.acl.ensure_fenced']);
            $on(self::Relist, 'incus.volume.list');
            $gateway(self::Verify);
            foreach (range(0, self::RuleSlots - 1) as $i) {
                $on("rule-{$i}", 'ufw.ensure_rule', ['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced']);
            }
            $on(self::Discard, 'discard', ['discard.fenced', 'discard.legacy'], $id);
            foreach (array_keys(self::files($id)) as $file) {
                $on($file, 'file.ensure');
            }

            return $chain;
        };
    }

    /**
     * The Node files main removes, in its order: the mail activation folder, the mirror and its seed staging, the task base scratch,
     * the hibernation files, and last the executor's emptied freeze-state folder, which `discard` keeps.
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
        $inner = isset($container['inner_volume']) ? ValidatedData::string($container['inner_volume']) : null;
        [$kind, $slot] = explode('-', $step, 2) + [1 => ''];
        $volume = static fn (string $volume): array => ['project' => $project, 'pool' => $pool, 'name' => $volume, 'state' => 'absent',
            'timeout_ms' => 300_000, 'with_snapshots' => true];
        $list = static fn (string $prefix): array => ['project' => $project, 'pool' => $pool, 'timeout_ms' => 30_000, 'name_prefix' => $prefix];
        $files = self::files((string) $operation->target_id);

        return match (true) {
            // main's one step, which only an Operation bound before this release names: its order is never signed again.
            $step === self::LegacyStep => Arr::only($container, ['project', 'name', 'pool', 'acl', 'inner_volume']),
            $step === self::Read => ['project' => $project, 'name' => $name, 'timeout_seconds' => 30, 'expanded' => true],
            $step === self::Stop => ['project' => $project, 'name' => $name, 'state' => 'stopped', 'force' => true, 'timeout_seconds' => 300],
            // Forced, as main's `incus delete --force`: a container that started again after the stop still goes.
            $step === self::Delete => ['project' => $project, 'name' => $name, 'state' => 'absent', 'force' => true, 'timeout_seconds' => 300],
            $kind === 'detach' => ['project' => $project, 'instance' => $name, 'device' => self::disks($run)[(int) $slot]['key'], 'state' => 'absent', 'timeout_ms' => 60_000],
            // Only this Instance's own volumes: the spares by their prefix, the container's volume by its name.
            $step === self::Volumes => $list('spare-'.$inner.'-'),
            $step === self::Relist => $list($name),
            $step === self::Rules => ['comment_prefix' => ValidatedData::string($container['firewall_prefix'])],
            $step === 'acl' => ['project' => 'default', 'name' => ValidatedData::string($container['acl']), 'state' => 'absent', 'timeout_ms' => 60_000],
            $step === self::Inner => $volume((string) $inner),
            $step === self::Build => $volume('build-'.$inner),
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
            $step === self::Stop => $read()['state'] === 'present' && $read()['status'] !== 'Stopped' && $read()['ephemeral'] !== true,
            $kind === 'detach' => $read()['state'] === 'present' && count(self::disks($run)) > (int) $slot,
            $step === self::Delete => $read()['state'] === 'present',
            $kind === 'spare' => count(self::spares($operation, $run)) > (int) $slot,
            $kind === 'rule' => count(self::rules($run)) > (int) $slot,
            str_starts_with($step, 'file-') || in_array($step, [self::Read, self::Volumes, self::Rules, self::Relist, self::Discard, self::Inner, self::Build, 'acl',
                self::Release, self::LegacyStep], true) => true,
            default => RouteWithdrawalSteps::needed(self::withdrawal($operation) ?? throw new LogicException("Step [{$step}] has no Route withdrawal."), $step, $run),
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        if (in_array($step, [self::Check, self::Guard, self::Plan, self::Verify, self::RulePlan], true)) {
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
     * Whether a failed removal failed at the container's stop, so its public step is `Stop the container`: the `stop` step, the
     * forced delete of a running ephemeral container that `stop` left to it (its stop is the delete's first act), or main's `remove`
     * that failed its stop.
     */
    public static function failedStopping(EngineRun $run): bool
    {
        $step = $run->failed();
        if ($step === null) {
            return false;
        }
        if ($step->name === self::Delete) {
            try {
                $read = self::read($run);
            } catch (EngineStepRefusal) {
                return false;
            }

            return $read['state'] === 'present' && $read['status'] !== 'Stopped' && $read['ephemeral'] === true;
        }

        return $step->name === self::Stop || ($step->name === self::LegacyStep && $step->error_code === 'instance.removal_stop_failed');
    }

    /**
     * Main's refusals, each `instance.removal_incomplete`, at the point where main refused: `check` a container that is not one on
     * the admitted pool, a custom volume a profile attaches (the primitive never edits a profile), and an answer that is not the
     * typed read; `guard`, after the stop, a container whose own configuration protects it from deletion, as its delete refused;
     * `plan` more spares than its slots; `verify` the container's volume still listed; `ruleplan` a rule the list cannot address
     * (main deleted it by its text) or more rules than its slots. A list that is not the typed inventory refuses where it is read.
     */
    private static function check(Operation $operation, string $step, EngineRun $run): string
    {
        $refuse = static fn (string $why): never => throw new EngineStepRefusal(self::Incomplete, $why);
        $container = self::container($operation);
        $read = in_array($step, [self::Check, self::Guard], true) ? self::read($run) : null;

        return match ($step) {
            self::Check => match (true) {
                $read === null || $read['state'] === 'absent' => 'absent',
                $read['type'] !== 'container' || (array_values(array_filter($read['disks'], static fn (array $disk): bool => $disk['key'] === 'root'))[0]['pool'] ?? null) !== $container['pool'] => $refuse('the admitted name is not a container on the admitted pool'),
                array_any($read['disks'], static fn (array $disk): bool => $disk['origin'] === 'profile' && $disk['pool'] !== null && $disk['source'] !== null)
                    || count(self::disks($run)) > self::DiskSlots => $refuse('a custom volume the removal cannot detach is attached'),
                default => 'checked',
            },
            // Incus reads a boolean key as true for `true`, `1`, `yes` or `on`, in any case.
            self::Guard => $read !== null && $read['state'] === 'present'
                && is_string($protection = $read['config']['security.protection.delete'] ?? null) && in_array(strtolower($protection), ['true', '1', 'yes', 'on'], true)
                ? $refuse('the container is protected from deletion') : 'unprotected',
            self::Plan => count(self::spares($operation, $run)) > self::SpareSlots ? $refuse('more owned spare volumes than the removal deletes') : 'planned',
            self::Verify => array_any(self::inventory($run, self::Relist, 'volumes'), static fn (array $volume): bool => $volume['type'] === 'container'
                && $volume['name'] === $container['name']) ? $refuse('an owned Incus resource still exists') : 'verified',
            default => array_any(self::rules($run), static fn (array $rule): bool => ($rule['unaddressable'] ?? false) === true) || count(self::rules($run)) > self::RuleSlots
                ? $refuse('an owned firewall rule cannot be deleted by its tuple') : 'planned',
        };
    }

    /**
     * The typed answer of `read`: `absent`, or `present` with its status, configuration, type, `ephemeral` and disks. Any other
     * answer refuses, so no step is skipped or sent from a guess.
     *
     * @return array{state: string, status: string, config: array<string, mixed>, type: string, ephemeral: bool, disks: list<array<string, mixed>>}
     */
    private static function read(EngineRun $run): array
    {
        $answer = self::answer($run, self::Read);
        if (($answer['state'] ?? null) === 'absent') {
            return ['state' => 'absent', 'status' => '', 'config' => [], 'type' => '', 'ephemeral' => false, 'disks' => []];
        }
        $disks = $answer['disks'] ?? null;
        if (($answer['state'] ?? null) !== 'present' || ! is_string($answer['status'] ?? null) || ! is_string($answer['type'] ?? null)
            || ! is_bool($answer['ephemeral'] ?? null) || ! is_array($answer['config'] ?? null) || ! is_array($disks) || ! array_is_list($disks)
            || ! array_all($disks, static fn (mixed $disk): bool => is_array($disk) && is_string($disk['key'] ?? null) && in_array($disk['origin'] ?? null, ['instance', 'profile'], true)
                && array_key_exists('pool', $disk) && array_key_exists('source', $disk))) {
            throw new EngineStepRefusal(self::Incomplete, 'the instance read is not the typed answer');
        }

        return ['state' => 'present', 'status' => $answer['status'], 'config' => ValidatedData::object($answer['config']), 'type' => $answer['type'],
            'ephemeral' => $answer['ephemeral'], 'disks' => array_map(ValidatedData::object(...), $disks)];
    }

    /** @return array<string, mixed> */
    private static function answer(EngineRun $run, string $step): array
    {
        $answer = json_decode($run->output($step) ?? '', true, 16);

        return is_array($answer) && ! array_is_list($answer) ? ValidatedData::object($answer) : throw new EngineStepRefusal(self::Incomplete, "the {$step} answer is not a JSON object");
    }

    /**
     * The container's own custom-volume disks, which its delete would otherwise refuse on.
     *
     * @return list<array<string, mixed>>
     */
    private static function disks(EngineRun $run): array
    {
        return array_values(array_filter(self::read($run)['disks'], static fn (array $disk): bool => $disk['origin'] === 'instance'
            && $disk['pool'] !== null && $disk['source'] !== null));
    }

    /**
     * A list's typed inventory: the field must be there as a list of objects, each volume with its type and name. A missing or
     * mistyped inventory refuses; it is never read as empty.
     *
     * @return list<array<string, mixed>>
     */
    private static function inventory(EngineRun $run, string $step, string $field): array
    {
        $rows = self::answer($run, $step)[$field] ?? null;
        $typed = is_array($rows) && array_is_list($rows) && array_all($rows, static fn (mixed $row): bool => is_array($row)
            && ($field !== 'volumes' || (is_string($row['type'] ?? null) && is_string($row['name'] ?? null))));

        return $typed ? array_map(ValidatedData::object(...), $rows) : throw new EngineStepRefusal(self::Incomplete, "the {$step} answer holds no typed {$field}");
    }

    /** @return list<array<string, mixed>> */
    private static function rules(EngineRun $run): array
    {
        return self::inventory($run, self::Rules, 'rules');
    }

    /**
     * The spares of the inner volume the prefix list holds, by main's pattern.
     *
     * @return list<string>
     */
    private static function spares(Operation $operation, EngineRun $run): array
    {
        $inner = self::container($operation)['inner_volume'] ?? null;
        if (! is_string($inner)) {
            return [];
        }

        return array_values(array_filter(array_map(static fn (array $volume): string => $volume['type'] === 'custom' ? ValidatedData::string($volume['name']) : '',
            self::inventory($run, self::Volumes, 'volumes')), static fn (string $name): bool => preg_match('/\Aspare-'.preg_quote($inner, '/').'-(seed-)?[0-9a-f]+\z/', $name) === 1));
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
