<?php

declare(strict_types=1);

namespace App\Providers\Domains;

use App\Domain\Instances\InstanceLifecycleContribution;
use App\Models\Instance;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

final class WakeProofServiceProvider extends ServiceProvider
{
    public function register(): void
    {
        $this->app->singleton(WakeProofObserver::class);
        $this->app->tag(WakeProofObserver::class, InstanceLifecycleContribution::class);
    }
}

final class WakeProofObserver implements InstanceLifecycleContribution
{
    public function assertCreateAvailable(): void {}

    public function createPairing(Operation $operation): ?array
    {
        return null;
    }

    public function projectCreate(Instance $instance, array $server): void {}

    public function registered(Instance $instance): bool
    {
        return false;
    }

    public function projectRename(Instance $instance, string $label): void {}

    public function projectDestroy(Instance $instance): void {}

    public function projectWake(Instance $instance, bool $retryQueueFailure = false): void
    {
        $wake = Operation::query()->where('kind', 'instance.wake')->where('target_type', 'instance')
            ->where('target_id', $instance->id)->sole();
        $record = ['operation_id' => $wake->id, 'status' => $wake->status->value,
            'lock_released' => $wake->lock_key === null, 'committed' => DB::transactionLevel() === 0];
        file_put_contents(dirname(DB::connection()->getDatabaseName()).'/wake-follow-up.jsonl',
            json_encode($record, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
    }

    public function projectServerVersion(Instance $instance, string $serverVersion): void {}
}
