<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Infrastructure;

use App\Actions\Processes\CreateProcessAction;
use App\Actions\Processes\DestroyProcessAction;
use App\Actions\Processes\UpdateProcessAction;
use App\Data\Processes\UpdateProcessData;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Processes\ProcessOwnershipClaim;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Support\Sleep;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Domain\AiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Models\AiRouterProcessSource;
use SensitiveParameter;

final readonly class NativeAiRouterRuntimeLifecycle implements AiRouterRuntimeLifecycle
{
    /** How long setup waits for the collector's Process Operation; the lifecycle lock (600 s) covers it and the Caddy wait. */
    public const int WaitSeconds = 240;

    private const int PollMilliseconds = 500;

    public function __construct(
        private CreateProcessAction $add,
        private DestroyProcessAction $remove,
        private AiRouterSourceRemoval $source,
        private AgentDelivery $delivery,
        private UpdateProcessAction $update,
    ) {}

    public function converge(
        Node $node,
        #[SensitiveParameter]
        array $environment,
    ): void {
        $existing = Process::query()->where('owner_type', Node::class)
            ->where('owner_id', $node->id)->where('name', AiRouterProcess::NAME)->first();
        if ($existing !== null) {
            // Before any collector write or Node call: an engine run holding the collector Process is not disturbed.
            EngineTargetFence::free(OperationStore::lockKey('process', $existing->id));
        }
        app(ProcessOwnershipClaim::class)->forNode($node->id, AiRouterProcess::NAME);
        $revision = $this->delivery->pin($node);
        $source = $existing === null ? null : AiRouterProcessSource::query()->firstOrNew(['process_id' => $existing->id]);
        if ($source !== null && $source->source_revision !== $revision) {
            $source->activation_pending = true;
            $source->source_revision = null;
            $source->save();
        }
        $this->source->remove($node);
        if ($existing !== null && $source?->activation_pending) {
            // Unit convergence consumes source activation intent, even when the unit bytes already match.
            $existing->systemd_activation_pending = true;
            $existing->save();
        }
        $data = AiRouterProcess::data($node, $environment);

        // The normal Process create or update writes the unit's root-only environment file from its operation secret; the
        // collector's environment holds the management key, tokens and cache password, so it never goes into the unit.
        $process = Process::query()->where('owner_type', Node::class)
            ->where('owner_id', $node->id)->where('name', AiRouterProcess::NAME)->first();
        $operation = $process === null
            ? $this->add->admit($data)
            : $this->update->admit($process, new UpdateProcessData($data, [
                'runtime', 'command', 'image', 'working_directory', 'environment', 'ports', 'volumes',
                'restart_policy', 'keep_alive', 'restart_on_deploy', 'user',
            ]));
        $this->await($operation);
        $process = Process::query()->where('owner_type', Node::class)
            ->where('owner_id', $node->id)->where('name', AiRouterProcess::NAME)->sole();

        $source ??= AiRouterProcessSource::query()->firstOrNew(['process_id' => $process->id]);

        $source->source_revision = $revision;
        $source->activation_pending = false;
        $source->save();
    }

    /**
     * Waits for the collector's Process Operation. It holds no Process lease or fence while it waits: the admission took and
     * released them, and the lifecycle lock it runs under is one no Process Operation takes.
     */
    private function await(Operation $admitted): void
    {
        $deadline = now()->addSeconds(self::WaitSeconds);
        while (true) {
            $operation = Operation::query()->find($admitted->id);
            if ($operation instanceof Operation && $operation->status->terminal()) {
                if ($operation->status !== OperationStatus::Succeeded) {
                    throw new ResourceOperationException('ai_router.collector_failed',
                        "The collector Process Operation [{$operation->id}] {$operation->status->value}.", 502,
                        details: ['operation_id' => $operation->id, 'error_code' => $operation->error_code ?? 'operation.'.$operation->status->value]);
                }

                return;
            }
            if (now()->greaterThanOrEqualTo($deadline)) {
                throw new ResourceOperationException('ai_router.collector_pending',
                    "The collector Process Operation [{$admitted->id}] is still running.", 409, details: ['operation_id' => $admitted->id]);
            }
            Sleep::for(self::PollMilliseconds)->milliseconds();
        }
    }

    public function remove(Node $node): void
    {
        $processes = Process::query()
            ->where('owner_type', Node::class)
            ->where('owner_id', $node->id)
            ->where('name', AiRouterProcess::NAME)
            ->get();

        foreach ($processes as $process) {
            $this->remove->execute($process, removedByOwningRole: true);
        }

        $this->source->remove($node);
    }
}
