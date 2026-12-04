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
use App\Domain\Operations\RustGatewayRouting;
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

            $rust = ! $replace && $target === null && $context->environment === 'development'
                && ! $context->laravel && $context->executionUser !== 'root'
                && ! $instance->runtime()->exists()
                && $context->node->roles()->where('role', 'app-dev')->where('status', 'active')->exists()
                && $this->canReadSealed($context->nodeId);
            if ($rust) {
                $recipient = ExecutorOrderSigner::fromConfig()->sealRecipient();
                $operation = $this->operations->execute('instance.env_import', 'instance', $instance->id, $instance->node_id,
                    [...$input, 'node_id' => $instance->node_id], $caller, $requestId, start: false);
                app(RustInstanceAdmission::class)->bind($operation, [
                    'instance_plan' => 'instance.env_import.host',
                    'seal_recipient' => $recipient,
                ]);

                return $operation;
            }

            return $this->operations->execute('instance.env_import', 'instance', $instance->id, $instance->node_id,
                $input, $caller, $requestId);
        });
    }

    private function canReadSealed(int $node): bool
    {
        if (RustGatewayRouting::socket('instance') === '' || config()->string('orbit.rust_engine_socket') === '') {
            return false;
        }
        $bus = app(MachineBus::class);
        $reads = ['account.read', 'file.read'];

        return in_array('file.read_sealed_guard', $bus->nodeFeatures($node), true)
            && array_diff($reads, $bus->nodeActions($node)) === []
            && array_diff($reads, $bus->nodeTargetActions($node)) === [];
    }
}
