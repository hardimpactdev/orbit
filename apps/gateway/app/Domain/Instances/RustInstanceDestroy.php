<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Routes\RouteWithdrawalSteps;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Facades\DB;

final readonly class RustInstanceDestroy
{
    public const string Plan = 'instance.destroy.development-clone';

    public function __construct(private RustEngineWorker $worker) {}

    /** @param array<string, mixed> $input */
    public function requested(array $input): bool
    {
        return request()->routeIs('instance:destroy')
            && ! RustGatewayRouting::excludes(InstanceDestroyEngineFlow::Kind)
            && RustGatewayRouting::socket('instance') !== ''
            && self::qualified($input)
            && $this->worker->supportsLocalPlan(self::Plan);
    }

    /** @param array<string, mixed> $input */
    private static function qualified(array $input): bool
    {
        if (($input['container_destroy'] ?? null) === null
            || data_get($input, 'container_destroy.inner_volume') !== null
            || data_get($input, 'container_destroy.ci_hold') !== null) {
            return false;
        }
        $renders = $input['route_engine'] ?? [];
        if (! is_array($renders)) {
            return false;
        }
        foreach ($renders as $render) {
            if (! is_array($render) || ($render['pools'] ?? []) !== [] || ($render['pool_removed'] ?? false) === true) {
                return false;
            }
        }

        return true;
    }

    public static function binds(Operation $operation): bool
    {
        return self::matchesPlan($operation) && self::qualified($operation->input);
    }

    private static function matchesPlan(Operation $operation): bool
    {
        return $operation->kind === InstanceDestroyEngineFlow::Kind
            && ($operation->input['rust_destroy'] ?? null) === self::Plan
            && $operation->operation_version === 1
            && $operation->parent_operation_id === null
            && $operation->target_type === 'instance';
    }

    public static function owns(Operation $operation): bool
    {
        // A prepared Rust graph can include nested cleanup steps that the PHP binder never emits.
        return self::matchesPlan($operation)
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id)
            && RustEngineWorker::owns($operation)
            && data_get($operation->state, 'engine.plan') === self::Plan;
    }

    /**
     * Resolve one withdrawal step reserved by the worker. Use the same publication renderer and proofs as the PHP-owned
     * definition, with the outputs from this Operation's already-settled steps. Rust still owns each order and receipt.
     */
    public function resolveWithdrawal(int $id): bool
    {
        $operation = Operation::query()->findOrFail($id);
        $name = data_get($operation->state, 'engine.withdrawal_requested');
        if (! self::owns($operation) || $operation->status->terminal() || ! is_string($name)
            || data_get($operation->state, 'engine.withdrawal_work.name') === $name) {
            return false;
        }
        $steps = OperationEngineStep::query()->where('operation_id', $id)->orderBy('id')->get()->keyBy('name')->all();
        $step = $steps[$name] ?? null;
        if ($step?->status !== 'pending' || ! self::withdrawal($name)
            || ! array_all($step->after, static fn (string $dependency): bool => ($steps[$dependency] ?? null)?->status === 'done')) {
            return false;
        }
        $flow = app(InstanceDestroyEngineFlow::class);
        $run = new EngineRun($id, $steps, ValidatedData::integer(data_get($operation->state, 'engine.started_ms')), null);

        if ($name === 'release') {
            // The marker and freed hold commit with the response. A lost delivery must not recompute the release result.
            return DB::transaction(fn (): bool => self::saveWork($id, $name, static fn (Operation $locked): array => [
                'output' => $flow->local($locked, $name, $run),
            ]));
        }
        try {
            if ($step->node_id === 0) {
                $work = ['output' => $flow->local($operation, $name, $run)];
            } elseif (! $flow->needed($operation, $name, $run)) {
                $work = ['output' => 'not needed'];
            } else {
                $work = ['input' => $flow->input($operation, $name, $run)];
            }
        } catch (EngineStepRefusal $refusal) {
            $work = ['code' => mb_strcut($refusal->errorCode, 0, 128), 'detail' => mb_strcut($refusal->detail, 0, 4096)];
        }

        return DB::transaction(fn (): bool => self::saveWork($id, $name, static fn (): array => $work));
    }

    private static function withdrawal(string $name): bool
    {
        return $name === 'release' || str_contains($name, '-') && in_array(explode('-', $name, 2)[0], RouteWithdrawalSteps::Kinds, true);
    }

    /** @param Closure(Operation): array<string, mixed> $work */
    private static function saveWork(int $id, string $name, Closure $work): bool
    {
        $operation = Operation::query()->lockForUpdate()->findOrFail($id);
        $state = $operation->state ?? [];
        if (! self::owns($operation) || $operation->status->terminal() || $operation->cancel_requested_at !== null
            || data_get($state, 'engine.withdrawal_requested') !== $name
            || data_get($state, 'engine.withdrawal_work.name') === $name) {
            return false;
        }
        $engine = ValidatedData::object($state['engine'] ?? []);
        $state['engine'] = [...$engine, 'withdrawal_work' => ['name' => $name, ...$work($operation)]];
        $operation->update(['state' => $state]);

        return true;
    }
}
