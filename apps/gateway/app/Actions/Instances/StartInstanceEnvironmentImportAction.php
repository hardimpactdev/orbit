<?php

declare(strict_types=1);

namespace App\Actions\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Environment\InstanceEnvironmentContextResolver;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Admit one env:import Operation with a frozen checkout placement. */
final readonly class StartInstanceEnvironmentImportAction
{
    public function __construct(private StartOperationAction $operations, private OperationIdempotency $idempotency,
        private InstanceEnvironmentContextResolver $contexts) {}

    public function execute(Instance $instance, bool $replace, ?string $caller = null, ?string $requestId = null): Operation
    {
        if (($replay = $this->idempotency->replay('instance.env_import')) !== null) {
            return $replay;
        }
        InstanceContainer::assertCheckout($instance);

        return DB::transaction(function () use ($instance, $replace, $caller, $requestId): Operation {
            $target = ProductionContainerRelease::target($instance->refresh());
            $context = $this->contexts->resolve($instance, true, productionContainer: $target !== null);
            $input = ['instance_id' => $instance->id, 'replace' => $replace,
                'direct_import' => ['node_id' => $context->nodeId, 'base' => $context->path, 'user' => $context->executionUser]];

            if ($target !== null) {
                $input['production_control'] = $target;
            }

            // Phase 1: the Rust engine reads every admitted placement through the executor; admission moves to Rust in phase 2.
            // A placement or Node it cannot serve is refused before anything is recorded: there is no Swamp path.
            if (! $this->canRead($context->nodeId, $target !== null)) {
                throw new ResourceOperationException('env.executor_unavailable',
                    'The Instance Node\'s executor cannot read this environment. Converge the Node and try again.', 409);
            }
            $operation = $this->operations->execute('instance.env_import', 'instance', $instance->id, $instance->node_id,
                [...$input, 'node_id' => $instance->node_id], $caller, $requestId, start: false);
            app(RustInstanceAdmission::class)->bind($operation, [
                'instance_plan' => 'instance.env_import.host',
                'seal_recipient' => ExecutorOrderSigner::fromConfig()->sealRecipient(),
            ]);

            return $operation;
        });
    }

    /**
     * Whether the Node's executor reports what the read of this placement uses: on the Node, the owner-guarded sealed read and
     * the account; inside the serving release container, the sealed and guest reads, the `live` link's revision, clear content
     * for the release records, the guest account and the container's identity.
     */
    private function canRead(int $node, bool $release): bool
    {
        // The read runs on the Rust engine worker, not behind the instance family's HTTP routing: the engine is what it needs.
        if (config()->string('orbit.rust_engine_socket') === '') {
            return false;
        }
        $bus = app(MachineBus::class);
        [$reads, $features] = $release
            ? [['account.read', 'file.read', 'incus.instance.read'], ['file.read_at', 'file.read_sealed', 'file.read_link_revision', 'file.read_content']]
            : [['account.read', 'file.read'], ['file.read_sealed_guard']];

        return array_diff($features, $bus->nodeFeatures($node)) === []
            && array_diff($reads, $bus->nodeActions($node)) === []
            && array_diff($reads, $bus->nodeTargetActions($node)) === [];
    }
}
