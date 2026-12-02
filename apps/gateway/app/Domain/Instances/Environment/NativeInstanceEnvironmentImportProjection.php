<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Infrastructure\Swamp\SwampVaultExecutionCopy;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/**
 * Swamp copies the Node's .env into its vault; the terminal projection reads that key once, checks its sha256,
 * parses and stores the values, then deletes the key. Values never enter run inputs, outputs or Operation records.
 */
final readonly class NativeInstanceEnvironmentImportProjection implements DirectOperationProjection
{
    public const string Vault = 'orbit-control-inputs';

    public function __construct(
        private DirectOperation $direct,
        private InstanceEnvironmentContextResolver $contexts,
        private InstanceEnvironmentImporter $importer,
        private InstanceEnvironmentStore $store,
        private InstanceEnvironmentOperationLock $lock,
    ) {}

    public static function key(Operation $operation): string
    {
        return 'instance-env-import.content.'.$operation->id;
    }

    public function input(Operation $operation): array
    {
        [$instance, $plan, $target] = $this->inputPlacement($operation);

        return ['intent' => ['base' => $plan['base'], 'user' => $plan['user'],
            ...($target !== null ? ['production_control' => $target] : []),
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)], 'execution_secrets' => []];
    }

    /** @return array{Instance, array<string,mixed>, array<string,mixed>|null} */
    private function inputPlacement(Operation $operation): array
    {
        $plan = ValidatedData::object($operation->input['direct_import']);
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);
        $target = $this->checkedTarget($instance, $operation);
        $context = $this->contexts->resolve($instance, true, productionContainer: $target !== null);
        if ($operation->node_id !== $instance->node_id || $plan['node_id'] !== $context->nodeId || $plan['base'] !== $context->path
            || $plan['user'] !== $context->executionUser) {
            throw new ResourceOperationException('operation.execution_forbidden', 'The Instance environment placement changed after admission.', 422);
        }

        return [$instance, $plan, $target];
    }

    /** @return array<string,mixed>|null */
    private function checkedTarget(Instance $instance, Operation $operation): ?array
    {
        $target = ProductionContainerRelease::target($instance);
        if ($target !== ($operation->input['production_control'] ?? null)) {
            throw new ResourceOperationException('env.configuration_changed', 'The serving release changed after the import was admitted.', 409);
        }

        return $target;
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = $data['status'] ?? null;
        $code = ValidatedData::nullableString($data['error_code'] ?? null);
        $result = [];
        if ($status === OperationStatus::Succeeded->value && ! $operation->refresh()->status->terminal()) {
            try {
                $result = $this->import($operation, ValidatedData::object($data['result'] ?? []));
            } catch (ResourceOperationException $exception) {
                [$status, $code, $result] = [OperationStatus::Failed->value, $exception->errorCode, ['error_code' => $exception->errorCode]];
            }
        } elseif (in_array($status, [OperationStatus::Failed->value, OperationStatus::Interrupted->value], true)) {
            $run = ValidatedData::object($data['result'] ?? []);
            $steps = is_array($run['steps'] ?? null) ? $run['steps'] : [];
            $failed = is_array($steps['Stage .env for the copy'] ?? null) ? $steps['Stage .env for the copy'] : [];
            $code = ($failed['status'] ?? null) === 'failed' && ($failed['exit_code'] ?? null) === 3 ? 'env.import_source_missing' : ($code ?? 'operation.native_failed');
            $result = ['error_code' => $code];
        }
        // The key held the file's values; nothing keeps them after the import, also after a refusal.
        if (in_array($status, [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Interrupted->value, OperationStatus::Cancelled->value], true)) {
            app(SwampScheduleWorkflows::class)->deleteSecret(self::Vault, self::key($operation));
        }

        return DB::transaction(fn (): Operation => $this->direct->project($operation, [...$data, 'status' => $status, 'error_code' => $code], $result));
    }

    /** Settle the sealed Node read once, in the same transaction that stores the imported values. */
    public static function applyEngine(int $id): void
    {
        app(self::class)->settleEngine($id);
    }

    private function settleEngine(int $id): void
    {
        DB::transaction(function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            $state = ValidatedData::object($operation->state ?? []);
            $engine = ValidatedData::object($state['engine'] ?? []);
            $outcome = $engine['instance_outcome'] ?? null;
            if ($operation->status->terminal() || $operation->kind !== 'instance.env_import'
                || ($engine['owner'] ?? null) !== 'rust' || ($engine['instance_plan'] ?? null) !== 'instance.env_import.host'
                || ! is_array($outcome)) {
                return;
            }

            $status = ValidatedData::string($outcome['status']);
            $code = ValidatedData::nullableString($outcome['error_code'] ?? null);
            $result = [];
            if ($status === OperationStatus::Succeeded->value) {
                try {
                    $this->inputPlacement($operation);
                    $result = $this->importContents($operation, $outcome, $this->openRanges($outcome));
                } catch (ResourceOperationException $exception) {
                    [$status, $code] = [OperationStatus::Failed->value, $exception->errorCode];
                }
            }
            if ($code !== null) {
                $result = ['error_code' => $code];
            }

            unset($outcome['sealed_ranges'], $engine['seal_recipient']);
            $engine['instance_outcome'] = $outcome;
            $engine['start_pending'] = false;
            $state['engine'] = $engine;
            $operation->forceFill(['state' => $state])->save();
            $finished = ValidatedData::integer($engine['finished_ms']);
            $this->direct->project($operation, [
                'run_id' => 'engine-'.$id,
                'status' => $status,
                'error_code' => $code,
                'started_at' => Carbon::createFromTimestampMs(ValidatedData::integer($engine['started_ms'] ?? $finished))->toIso8601ZuluString(),
                'finished_at' => Carbon::createFromTimestampMs($finished)->toIso8601ZuluString(),
            ], $result);
        }, attempts: 3);
    }

    /** @param array<string,mixed> $outcome */
    private function openRanges(array $outcome): string
    {
        $ranges = $outcome['sealed_ranges'] ?? null;
        if (! is_array($ranges) || ! array_is_list($ranges) || count($ranges) < 1 || count($ranges) > 32) {
            throw self::unconfirmed();
        }
        $contents = '';
        $signer = ExecutorOrderSigner::fromConfig();
        foreach ($ranges as $index => $range) {
            if (! is_string($range) || strlen($range) > 43756) {
                throw self::unconfirmed();
            }
            try {
                $bytes = $signer->open($range);
            } catch (RuntimeException) {
                throw self::unconfirmed();
            }
            if (strlen($bytes) > 32768 || ($index < count($ranges) - 1 && strlen($bytes) !== 32768)) {
                throw self::unconfirmed();
            }
            $contents .= $bytes;
        }

        return $contents;
    }

    private static function unconfirmed(): ResourceOperationException
    {
        return new ResourceOperationException('env.import_unconfirmed', 'The imported file does not match the size and hash the run reported.', 409);
    }

    /**
     * @param  array<string,mixed>  $run
     * @return array<string,mixed>
     */
    private function import(Operation $operation, array $run): array
    {
        $contents = app(SwampVaultExecutionCopy::class)->readSecret(self::Vault, self::key($operation));

        return $this->importContents($operation, $run, $contents);
    }

    /**
     * @param  array<string,mixed>  $run
     * @return array<string,mixed>
     */
    private function importContents(Operation $operation, array $run, #[\SensitiveParameter] string $contents): array
    {
        if (($run['size'] ?? null) !== strlen($contents) || ! is_string($run['sha256'] ?? null) || hash('sha256', $contents) !== $run['sha256']) {
            throw self::unconfirmed();
        }
        $instance = Instance::query()->findOrFail($operation->target_id);

        return $this->lock->run([$instance->id], function () use ($instance, $operation, $contents): array {
            $target = $this->checkedTarget($instance->refresh(), $operation);
            $context = $this->contexts->resolve($instance, requireActiveNode: true, productionContainer: $target !== null);
            $values = $this->importer->parse($contents);
            if ($context->laravel) {
                $values['APP_URL'] = 'https://{{instance.domain}}';
                if (($values['APP_KEY'] ?? null) === '') {
                    $values['APP_KEY'] = LaravelApplicationKey::storedOrGenerated($instance);
                }
            }

            return $this->store->import($context, $values, ($operation->input['replace'] ?? false) === true)->toArray();
        });
    }
}
