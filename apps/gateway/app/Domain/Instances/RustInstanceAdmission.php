<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Models\Operation;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Support\Facades\DB;
use Throwable;

/** Binds worker ownership within stock Instance admission, before the queued intent can dispatch. */
final readonly class RustInstanceAdmission
{
    private const string Selected = 'orbit.instance_rust_admission';

    public static function keepsPhpAdmission(Request $request, Route $route): bool
    {
        if (! $route->named('instance:setup')) {
            return false;
        }
        $request->attributes->set(self::Selected, true);

        return true;
    }

    public static function selected(): bool
    {
        return request()->attributes->get(self::Selected) === true;
    }

    /** @param array<string, mixed> $plan */
    public function bind(Operation $operation, array $plan): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }

        $now = now()->getTimestampMs();
        $engine = ['owner' => 'rust', 'admitted_ms' => $now, 'start_pending' => true, ...$plan];
        $state = [
            ...($operation->state ?? []),
            'swamp_run_id' => EngineRun::runIdOf($operation->id),
            'engine' => $engine,
        ];
        unset($state['swamp_start']);
        $operation->state = $state;
        $seconds = OperationRunBudgets::seconds($operation);
        $state['engine'] = [...$engine, 'budget_seconds' => $seconds, 'deadline_ms' => $now + 1000 * $seconds];
        app(OperationStore::class)->change($operation, ['state' => $state]);
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                // The reconciler nudge retries the start using the same Operation identity.
                report($exception);
            }
        });
    }
}
