<?php

declare(strict_types=1);

namespace App\Actions\Operations;

use App\Domain\Engine\RustHostControl;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Operations\RouteWriteNodes;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Operation;
use Closure;

/** Records validated intent, then submits its single native workflow after commit, or records a no-run success (R1). */
final readonly class StartOperationAction
{
    public function __construct(private OperationStore $store, private OperationIdempotency $idempotency) {}

    /** @param array<string,mixed> $input
     * @param  list<string>  $supersedes
     * @param  bool  $start  False records the Operation queued without its run: the caller then ends it, or starts the run with
     *                       SwampDispatch::start (the wake's agent resume, InstanceWake).
     */
    public function execute(string $kind, string $targetType, int $targetId, ?int $nodeId, array $input, ?string $triggeredBy, ?string $requestId, array $supersedes = [], ?string $expectedWriter = null, ?string $lockKey = null, bool $start = true, ?Operation $parent = null, bool $workerPublication = false): Operation
    {
        app(DirectOperation::class)->writer($kind);
        if (($existing = $this->idempotency->replay($kind, $parent)) !== null) {
            return $existing;
        }
        $operation = $this->store->create($kind, $targetType, $targetId, $nodeId, $input, $triggeredBy, $requestId, $lockKey, $parent, prepareNativeStart: ! $workerPublication, workerPublication: $workerPublication, bindRuntimeAtAdmission: $start && ! $workerPublication);
        // A Route write beside an engine-run Route update on one of its Nodes is refused, never queued behind it.
        if ($start && $operation->wasRecentlyCreated) {
            RouteWriteNodes::refuseBesideEngine($operation);
        }
        // A Route write that finds one of its Nodes held waits (status waiting) and starts when the Nodes are free.
        if ($start && $operation->wasRecentlyCreated && ! RustHostControl::owns($operation) && app(RoutePublicationHolds::class)->admit($operation)) {
            app(SwampDispatch::class)->start($operation);
        }

        return $operation;
    }

    /**
     * R1: validated intent that needs no Node work becomes a succeeded Operation at once, with no native run.
     * The caller writes the record change in the same transaction. `$with` runs once for a new record, after its create took the lock
     * key and before its success; its answer joins the result. `$open` records it running instead, with its lock released: the
     * Operation that `$with` admitted ends it (TaskEnd::destroyEnded).
     *
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>  $result
     * @param  (Closure(): array<string,mixed>)|null  $with
     */
    public function record(string $kind, string $targetType, int $targetId, int $nodeId, array $input, array $result, ?string $triggeredBy, ?string $requestId, ?string $lockKey = null, ?Closure $with = null, bool $open = false): Operation
    {
        OperationKinds::executor($kind);
        if (($existing = $this->idempotency->replay($kind)) !== null) {
            return $existing;
        }
        // The lock key refuses a busy target, as a run would; the success releases it at once.
        $operation = $this->store->create($kind, $targetType, $targetId, $nodeId, $input, $triggeredBy, $requestId, $lockKey);
        if ($operation->wasRecentlyCreated) {
            $result = $with === null ? $result : [...$result, ...$with()];
            $this->store->change($operation, ['status' => $open ? OperationStatus::Running : OperationStatus::Succeeded, 'result' => $result,
                'started_at' => now(), 'finished_at' => $open ? null : now(), 'lock_key' => null]);
        }

        return $operation;
    }
}
