<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Firewall\FirewallEngineFlow;
use App\Domain\Instances\InstanceCompleteEngineFlow;
use App\Domain\Instances\InstanceCreateEngineFlow;
use App\Domain\Instances\InstanceDestroyEngineFlow;
use App\Domain\Instances\InstanceFinalizeEngineFlow;
use App\Domain\Instances\InstanceFleetEngineFlow;
use App\Domain\Operations\OperationStore;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskSyncEngineFlow;
use App\Models\Instance;
use App\Models\Operation;
use Closure;
use Throwable;

/**
 * Which Operation kinds run on the state machine (ADR 0271 N4): a kind moves as a whole, and runs on the engine only when
 * the Gateway setting names it and every Node its steps touch has reported the primitives, and the inputs, they need. Any other Operation
 * starts on Swamp.
 */
final readonly class EngineKinds
{
    /**
     * Each kind with its flow, as the flows register them (`EngineDefinition::Binding`). A new flow is one line here; a new kind
     * of an existing flow edits only that flow.
     *
     * @var array<string, class-string<EngineDefinition>>
     */
    public const array Definitions = [
        ...FirewallEngineFlow::Binding,
        ...RouteEngineFlow::Binding,
        ...RouteDestroyEngineFlow::Binding,
        ...RouteUpdateEngineFlow::Binding,
        ...InstanceCreateEngineFlow::Binding,
        ...InstanceDestroyEngineFlow::Binding,
        ...InstanceCompleteEngineFlow::Binding,
        ...InstanceFleetEngineFlow::Binding,
        ...InstanceFinalizeEngineFlow::Binding,
        ...TaskSyncEngineFlow::Binding,
        ...ProcessControlEngineFlow::Binding,
        ...ScheduleEnableEngineFlow::Binding,
    ];

    /** A kind that runs only on the engine, as part of another kind's flow, as its flow registers it (`EngineDefinition::Follows`). */
    private const array Follows = [
        ...InstanceFleetEngineFlow::Follows,
        ...InstanceCompleteEngineFlow::Follows,
        ...InstanceFinalizeEngineFlow::Follows,
    ];

    /**
     * The kinds with two plans, chosen per Project (`projects.engine_composed`), as their flows register them (`EnginePlans::Composable`).
     * A rollout record: it is deleted with the last predating plan (ADR 0271).
     *
     * @var list<string>
     */
    public const array Composable = [
        ...InstanceCreateEngineFlow::Composable,
        ...InstanceCompleteEngineFlow::Composable,
        ...InstanceFinalizeEngineFlow::Composable,
    ];

    /** The plans of a kind with two ({@see plan()}): the composed steps, or main's steps unchanged. */
    public const string Composed = 'composed';

    public const string Predating = 'predating';

    public function __construct(private MachineBus $bus) {}

    /** Whether the Operation's own kind, not the kind it follows, is one the target Instance's Project runs composed. */
    public static function composes(Operation $operation): bool
    {
        if (! in_array($operation->kind, self::Composable, true) || $operation->target_type !== 'instance') {
            return false;
        }
        $composed = Instance::query()->with('project')->find($operation->target_id)?->project?->engine_composed;

        return is_array($composed) && in_array($operation->kind, $composed, true);
    }

    /**
     * A kind's plan at admission: `composed` only when its Project runs the kind composed ({@see composes()}), the kind's own
     * conditions hold, and the Node reports every action and feature of the composed steps; else `predating`. A report it cannot
     * read, a Project it cannot read or composed steps it cannot build is the predating plan.
     *
     * @param  Closure(): bool  $conditions
     * @param  Closure(): list<StepSpec>  $composed
     */
    public function plan(Operation $operation, Closure $conditions, Closure $composed): string
    {
        try {
            if (! self::composes($operation) || ! $conditions()) {
                return self::Predating;
            }
            $actions = $features = [];
            foreach ($composed() as $step) {
                if ($step->node > 0) {
                    $actions[$step->node] ??= $this->bus->nodeActions($step->node);
                    $features[$step->node] ??= $this->bus->nodeFeatures($step->node);
                    if (! in_array($step->action, $actions[$step->node], true) || array_diff($step->features, $features[$step->node]) !== []) {
                        return self::Predating;
                    }
                }
            }
        } catch (Throwable) {
            return self::Predating;
        }

        return self::Composed;
    }

    /** The plan admission stored on the Operation; one with none runs main's steps. */
    public static function planOf(Operation $operation): string
    {
        return ($operation->input['plan'] ?? null) === self::Composed ? self::Composed : self::Predating;
    }

    /**
     * Stores a two-plan kind's plan in the Operation's input before the engine starts it (after `routes()`), so a Project toggle, a Node report or a
     * seed change after admission never switches the running Operation. A plan already stored stays.
     */
    public function bindPlan(Operation $operation): void
    {
        $stored = $operation->getOriginal('input');
        if (! isset(self::Definitions[$operation->kind]) || (is_array($stored) && isset($stored['plan']))) {
            return;
        }
        $definition = $this->definition($operation->kind);
        if ($definition instanceof EnginePlans) {
            // The plan `routes()` checked the steps with, when it ran on this Operation.
            $plan = $operation->input['plan'] ?? $definition->plan($operation);
            app(OperationStore::class)->change($operation, ['input' => [...$operation->input, 'plan' => $plan]]);
        }
    }

    public function definition(string $kind): EngineDefinition
    {
        $class = self::Definitions[$kind] ?? throw new ResourceOperationException('engine.kind_unknown', "Kind [{$kind}] has no engine definition.", 422);

        return app($class);
    }

    /** Whether this Operation starts on the state machine. */
    public function routes(Operation $operation): bool
    {
        $enabled = config('orbit.engine.kinds');
        if (! isset(self::Definitions[$operation->kind]) || ! is_array($enabled) || ! in_array(self::Follows[$operation->kind] ?? $operation->kind, $enabled, true)) {
            return false;
        }
        try {
            $actions = $features = [];
            $definition = $this->definition($operation->kind);
            // A two-plan kind is checked with the plan it would bind: the one stored, or the one admission chooses now.
            $probe = $operation;
            if ($definition instanceof EnginePlans && ! isset($operation->input['plan'])) {
                $probe = clone $operation;
                $probe->input = [...$operation->input, 'plan' => $definition->plan($operation)];
            }
            foreach ($definition->steps($probe) as $step) {
                if ($step->node > 0) {
                    $actions[$step->node] ??= $this->bus->nodeActions($step->node);
                    if (! in_array($step->action, $actions[$step->node], true)) {
                        return false;
                    }
                    if ($step->features !== []) {
                        $features[$step->node] ??= $this->bus->nodeFeatures($step->node);
                        if (array_diff($step->features, $features[$step->node]) !== []) {
                            return false;
                        }
                    }
                }
            }
            // Last, once every primitive is there: the kind's own admission, decided here once for the whole Operation.
            if ($definition instanceof EngineAdmission) {
                $definition->admit($probe);
            }
            // The plan these steps were checked with is the one admission binds ({@see bindPlan()}).
            $operation->input = $probe->input;
        } catch (EngineUnsupported) {
            return false;
        } catch (Throwable $exception) {
            report($exception);

            return false;
        }

        return true;
    }
}
