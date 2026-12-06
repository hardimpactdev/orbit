<?php

declare(strict_types=1);

namespace App\Domain\Instances\Deployment;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationStartRefusal;
use App\Domain\Operations\DirectOperationTimeout;
use App\Domain\Operations\DirectOperationWorkflowChoice;
use App\Domain\Operations\DirectOperationWorkflowInput;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * The full rollback intent for the native run, and its outcome from Swamp's own run data (docs/cli/instance/rollback.mmd).
 * The rollback row records the result; its commit and the commits it moved away from come from admission and history.
 */
final readonly class InstanceRollbackProjection implements DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationStartRefusal, DirectOperationTimeout, DirectOperationWorkflowChoice, DirectOperationWorkflowInput
{
    /** Each chart step and the error code its failure records. */
    private const array Codes = [
        'Activate release' => 'rollback.release_invalid',
        'Swap current' => 'deployment.selection_invalid',
        'Refresh PHP cache' => 'deployment.php_runtime_unconfirmed',
        'Restart Processes' => 'process.restart_failed',
        'Read current back' => 'deployment.selection_invalid',
        'Check the selection' => 'deployment.selection_invalid',
    ];

    public function __construct(
        private DirectOperation $direct,
        private InstanceDeploymentRecorder $history,
        private SwampSshExecutionInput $ssh,
    ) {}

    public function workflow(Operation $operation): string
    {
        return isset($operation->input['production_release']) ? ProductionContainerRelease::Workflow : 'operation-instance-rollback';
    }

    public function workflowInput(Operation $operation): array
    {
        return isset($operation->input['production_release']) ? app(ProductionContainerRelease::class)->workflowInput($operation) : $this->input($operation);
    }

    public function refused(Operation $operation): void
    {
        $this->timedOut($operation);
    }

    public function input(Operation $operation): array
    {
        if (isset($operation->input['production_release'])) {
            return ['intent' => $operation->input['production_release']];
        }

        $release = ValidatedData::string($operation->input['release']);
        $deployment = ValidatedData::object($operation->input['deployment']);
        $home = ValidatedData::string($deployment['home']);
        $links = [];
        // Each served application links its .env in the release; `current.next` comes last, so a removed release fails first.
        // The Swap current step then renames `current.next` over `current` in one atomic rename.
        $served = $deployment['served'];
        if (! is_array($served) || ! array_is_list($served)) {
            throw new \InvalidArgumentException('The admitted served applications must be a list.');
        }
        foreach ($served as $application) {
            $directory = ValidatedData::string(ValidatedData::object($application)['directory']);
            $links[] = ['path' => "{$home}/releases/{$release}/{$directory}/.env",
                'target' => str_repeat('../', 3 + substr_count($directory, '/'))."env/{$directory}/.env"];
        }
        $links[] = ['path' => "{$home}/current.next", 'target' => "releases/{$release}"];
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);

        return ['intent' => [
            'rollback' => ['instance_id' => $operation->target_id, 'release' => $release, 'user' => ValidatedData::string($deployment['user']), 'home' => $home, 'links' => $links],
            'php_input' => $operation->input['php_input'], 'runtime_definitions' => $operation->input['runtime_definitions'],
            'ssh_execution' => $this->ssh->forNode($instance->node),
        ], 'execution_secrets' => []];
    }

    public function applyReceipt(Operation $operation): void
    {
        if ($operation->kind !== 'instance.rollback' || ! RustReceiptPlan::owns($operation) || ! isset($operation->input['production_release'])) {
            throw new \RuntimeException('engine.receipt_outcome_invalid');
        }
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        $status = ValidatedData::string($outcome['status'] ?? '');
        if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new \RuntimeException('engine.receipt_outcome_invalid');
        }
        $observed = ValidatedData::object($engine['receipt_result'] ?? []);
        $receipt = $observed === [] ? null : json_encode([
            ...$observed, 'instance_id' => $operation->target_id, 'node_id' => $operation->node_id,
            'operation_id' => $operation->id, 'best_effort_steps' => [],
        ], JSON_THROW_ON_ERROR);
        $failure = ValidatedData::nullableString($outcome['error_code'] ?? null);
        $failed = match ($failure) {
            'deployment.selection_invalid' => 'Check release ownership',
            'deployment.not_ready' => 'Check the Instance candidate',
            'deployment.switch_failed' => 'Hand over the release',
            'deployment.selection_unconfirmed' => 'Read the serving release',
            'deployment.restore_unstable' => 'Restore the serving release',
            default => null,
        };
        // After a failed switch the plan restores the live release: `restored` is true once it confirmed that release, and
        // false when a restored unit did not stay up. A failure before the switch restores nothing and carries no flag.
        $restored = match (true) {
            $failure === 'deployment.restore_unstable' => false,
            $status === 'failed' && ($observed['restored'] ?? null) === true => true,
            default => null,
        };
        app(ProductionContainerRelease::class)->apply($operation, [
            ...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']),
                ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status,
            'error_code' => ($outcome['timed_out'] ?? null) === true ? 'operation.timed_out' : $failure,
            'result' => ['receipt' => $receipt],
            ...$restored === null ? [] : ['restored' => $restored],
            ...$failed === null ? [] : ['failure' => ['failed_step' => $failed, 'stderr_recorded' => false]],
        ]);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        if (isset($operation->input['production_release'])) {
            return app(ProductionContainerRelease::class)->apply($operation, $data);
        }

        return DB::transaction(function () use ($operation, $data): Operation {
            $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $wasTerminal = $locked->status->terminal();
            $status = ValidatedData::string($data['status']);
            if ($status === 'running') {
                return $this->direct->project($locked, $data, []);
            }
            $run = ValidatedData::object($data['result'] ?? []);
            $steps = ValidatedData::object($run['steps'] ?? []);
            // A forEach step reports each item under the step's name with an index.
            $of = static fn (string $label): array => array_values(array_map(static fn (mixed $step): ?string => is_array($step) && is_string($step['status'] ?? null) ? $step['status'] : null,
                array_filter($steps, static fn (string|int $name): bool => str_starts_with((string) $name, $label), ARRAY_FILTER_USE_KEY)));
            $activation = $of('Activate release');
            // `current` moved only when every link held and the rename over it succeeded.
            $activated = $activation !== [] && array_diff($activation, ['succeeded']) === [] && $of('Swap current') === ['succeeded'];
            $code = null;
            $failedStep = null;
            if ($status === 'failed') {
                $failed = ValidatedData::stringList(ValidatedData::object($run['summary'] ?? [])['failed_steps'] ?? []);
                $failedStep = 'native_execution';
                foreach (array_keys(self::Codes) as $label) {
                    if (array_any($failed, static fn (string $name): bool => str_starts_with($name, $label))) {
                        $failedStep = $label;
                        break;
                    }
                }
                $code = self::Codes[$failedStep] ?? ValidatedData::nullableString($data['error_code'] ?? null) ?? 'operation.native_failed';
            }
            $release = ValidatedData::string($locked->input['release']);
            $facts = ['deployment_id' => $locked->state['deployment_id'] ?? null, 'release' => $release,
                'selected_release' => $activated ? $release : null, 'commit' => ValidatedData::nullableString($locked->input['commit'] ?? null),
                'failed_step' => $failedStep];
            $projected = $this->direct->project($locked, [...$data, 'error_code' => $code ?? ValidatedData::nullableString($data['error_code'] ?? null)], $facts);
            if ($wasTerminal) {
                return $projected;
            }
            if ($activated) {
                $home = ValidatedData::string(ValidatedData::object($locked->input['deployment'])['home']);
                Instance::query()->whereKey($locked->target_id)->update(['checkout_path' => "{$home}/releases/{$release}"]);
            }
            $this->history->recordNative($this->row($locked), $status, $code, $facts);

            return $projected;
        });
    }

    public function timedOut(Operation $operation): void
    {
        $this->history->recordNative($this->row($operation), 'failed', ValidatedData::string($operation->error_code),
            ['release' => ValidatedData::string($operation->input['release']), 'selected_release' => null,
                'commit' => ValidatedData::nullableString($operation->input['commit'] ?? null), 'failed_step' => null]);
    }

    private function row(Operation $operation): InstanceDeployment
    {
        return InstanceDeployment::query()->where('instance_id', $operation->target_id)
            ->findOrFail(ValidatedData::integer($operation->state['deployment_id'] ?? null));
    }
}
