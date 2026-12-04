<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Actions\Instances\StartInstanceDestroyAction;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use Closure;
use Orbit\Extensions\Conn\Domain\ConnInstanceWorkState;

/** Conn consent, or a clean workspace read, precedes the existing forced engine. */
final readonly class DestroyConnInstanceAction
{
    public function __construct(private StartInstanceDestroyAction $destroy, private ConnInstanceWorkState $work) {}

    public function execute(Instance $instance, bool $acknowledgeUnsaved, Node $caller, string $requestId): Operation
    {
        if ($instance->name === DefaultInstanceName::Name) {
            throw new ResourceOperationException('instance.default_protected', 'The default Instance cannot be removed from Conn.', 409);
        }
        self::assertContainer($instance);
        if (! $acknowledgeUnsaved) {
            $this->work->assertRemovalSafe($instance);
        }

        // A running completion of the clone is cancelled in the same transaction, and the removal starts when it has ended.
        return $this->destroy->execute($instance, true, 'node:'.$caller->id, $requestId, cancelCompletion: true,
            within: static function (Closure $record) use ($caller): Operation {
                $operation = $record();
                $operation->update(['state' => [...($operation->state ?? []), 'conn_destroy_caller_node_id' => $caller->id]]);

                return $operation;
            }, removeSchedulesAtStart: true);
    }

    public static function assertContainer(Instance $instance): void
    {
        if (! $instance->runtime()->exists()) {
            throw new ResourceOperationException('instance.not_container', 'Conn removes only container Instances.', 409);
        }
    }
}
