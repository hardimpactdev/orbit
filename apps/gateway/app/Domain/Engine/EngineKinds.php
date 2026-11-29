<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Firewall\FirewallEngineFlow;
use App\Domain\Instances\InstanceCompleteEngineFlow;
use App\Domain\Instances\InstanceCreateEngineFlow;
use App\Domain\Instances\InstanceDestroyEngineFlow;
use App\Domain\Instances\InstanceFinalizeEngineFlow;
use App\Domain\Instances\InstanceFleetEngineFlow;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskSyncEngineFlow;
use App\Models\Operation;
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

    public function __construct(private MachineBus $bus) {}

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
            foreach ($definition->steps($operation) as $step) {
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
                $definition->admit($operation);
            }
        } catch (EngineUnsupported) {
            return false;
        } catch (Throwable $exception) {
            report($exception);

            return false;
        }

        return true;
    }
}
