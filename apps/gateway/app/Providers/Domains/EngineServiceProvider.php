<?php

declare(strict_types=1);

namespace App\Providers\Domains;

use App\Console\Commands\EngineConsumeCommand;
use App\Console\Commands\EngineKeysCommand;
use App\Console\Commands\EngineProcessCreateTargetCommand;
use App\Console\Commands\EngineProcessDestroyTargetCommand;
use App\Console\Commands\EngineProcessRemovalGuardCommand;
use App\Console\Commands\EngineProcessStopTargetCommand;
use App\Console\Commands\EngineProcessUpdateTargetCommand;
use App\Console\Commands\EngineProcessUpgradeTargetCommand;
use App\Console\Commands\EngineScheduleCreateTargetCommand;
use App\Console\Commands\EngineScheduleDestroyTargetCommand;
use App\Console\Commands\EngineScheduleDisableTargetCommand;
use App\Console\Commands\EngineScheduleEnableTargetCommand;
use App\Console\Commands\EngineScheduleRunTargetCommand;
use App\Console\Commands\EngineSetupCommand;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Infrastructure\Engine\EngineBus;
use Illuminate\Support\ServiceProvider;

/** The Gateway state machine and its machine bus (ADR 0271; docs/reference/gateway-engine.md). */
final class EngineServiceProvider extends ServiceProvider
{
    public function register(): void
    {
        // One connection per process for publishes; the consumer opens its own for subscriptions.
        $this->app->singleton(EngineBus::class);
        $this->app->bind(MachineBus::class, EngineBus::class);
        $this->app->bind(NodeReadBus::class, EngineBus::class);
    }

    public function boot(): void
    {
        if ($this->app->runningInConsole()) {
            $this->commands([EngineConsumeCommand::class, EngineKeysCommand::class, EngineProcessCreateTargetCommand::class, EngineProcessDestroyTargetCommand::class, EngineProcessRemovalGuardCommand::class, EngineProcessStopTargetCommand::class, EngineProcessUpdateTargetCommand::class, EngineProcessUpgradeTargetCommand::class, EngineScheduleCreateTargetCommand::class, EngineScheduleDestroyTargetCommand::class, EngineScheduleDisableTargetCommand::class, EngineScheduleEnableTargetCommand::class, EngineScheduleRunTargetCommand::class, EngineSetupCommand::class]);
        }
    }
}
