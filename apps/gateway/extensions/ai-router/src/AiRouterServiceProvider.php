<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter;

use App\Console\Scheduling\GatewaySchedule;
use App\Domain\DatabaseConnections\DatabaseConnectionRemovalGuard;
use App\Domain\DatabaseConnections\DatabaseConnectionUpdateHook;
use App\Domain\Fleet\NodeFootprintArtifact;
use App\Domain\GatewayReleases\GatewayReleaseFollowUp;
use App\Domain\Instances\ContainerModelRoute;
use App\Domain\Operations\DirectOperationContribution;
use App\Domain\Processes\Artifacts\ProcessArtifactPreset;
use App\Domain\Processes\ProcessRemovalGuard;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Routes\ContributedPrivateHostnames;
use App\Infrastructure\Caddy\Build\ContributedCaddySiteSource;
use App\Infrastructure\Firewall\ContributedNodeFirewallRules;
use App\Providers\ExtensionServiceProvider;
use Illuminate\Console\Scheduling\Schedule;
use Orbit\Extensions\AiRouter\Actions\ReconvergeAiRouterConnectionAction;
use Orbit\Extensions\AiRouter\Console\AiRouterModelForwarderCommand;
use Orbit\Extensions\AiRouter\Console\AiRouterTaskGuardCommand;
use Orbit\Extensions\AiRouter\Console\ConvergeAiRouterCommand;
use Orbit\Extensions\AiRouter\Console\ConvergeRoutedClientsCommand;
use Orbit\Extensions\AiRouter\Domain\AiRouterAccountControlClient;
use Orbit\Extensions\AiRouter\Domain\AiRouterCache;
use Orbit\Extensions\AiRouter\Domain\AiRouterClientMap;
use Orbit\Extensions\AiRouter\Domain\AiRouterConnectionOwnership;
use Orbit\Extensions\AiRouter\Domain\AiRouterDirectOperations;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcessOwnership;
use Orbit\Extensions\AiRouter\Domain\AiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Domain\AiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Domain\CliProxyApiArtifactPreset;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterCaddySiteSource;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterContainerModelRoute;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterFootprintArtifact;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterPrivateHostnames;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterTaskGuardFirewall;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterTaskGuardRelease;
use Orbit\Extensions\AiRouter\Infrastructure\ArrayAiRouterCache;
use Orbit\Extensions\AiRouter\Infrastructure\ConfiguredAiRouterCache;
use Orbit\Extensions\AiRouter\Infrastructure\HttpAiRouterAccountControlClient;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Infrastructure\RecordingAiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Infrastructure\RecordingAiRouterRuntimeLifecycle;

/** The ai-router extension. See [Extensions](/reference/extensions#the-extensions). */
final class AiRouterServiceProvider extends ExtensionServiceProvider
{
    /** @var array<class-string, class-string> */
    public array $bindings = [
        ContainerModelRoute::class => AiRouterContainerModelRoute::class,
        AiRouterAccountControlClient::class => HttpAiRouterAccountControlClient::class,
        RoutedAgentClients::class => AiRouterClientMap::class,
    ];

    public function name(): string
    {
        return 'ai-router';
    }

    public function description(): string
    {
        return 'Collects CLIProxyAPI provider quota and shows it on the AI router page.';
    }

    public function register(): void
    {
        parent::register();

        $this->app->singleton(ArrayAiRouterCache::class);
        $this->app->singleton(AiRouterCache::class, function ($app): AiRouterCache {
            if ($app->environment('testing')) {
                return $app->make(ArrayAiRouterCache::class);
            }

            return new ConfiguredAiRouterCache($app->make(AiRouterState::class), $app->make(ArrayAiRouterCache::class));
        });
        $this->app->singleton(AiRouterSnapshotStore::class);
        if ($this->app->environment('testing')) {
            $this->app->singleton(RecordingAiRouterRuntimeLifecycle::class);
            $this->app->singleton(RecordingAiRouterPublicationManager::class);
            $this->app->singleton(AiRouterRuntimeLifecycle::class, static fn ($app): AiRouterRuntimeLifecycle => $app->make(RecordingAiRouterRuntimeLifecycle::class));
            $this->app->singleton(AiRouterPublicationManager::class, static fn ($app): AiRouterPublicationManager => $app->make(RecordingAiRouterPublicationManager::class));
        } else {
            $this->app->bind(AiRouterRuntimeLifecycle::class, NativeAiRouterRuntimeLifecycle::class);
            $this->app->bind(AiRouterPublicationManager::class, NativeAiRouterPublicationManager::class);
        }
        $this->contribute(DatabaseConnectionUpdateHook::class, ReconvergeAiRouterConnectionAction::class);
        $this->contribute(DatabaseConnectionRemovalGuard::class, AiRouterConnectionOwnership::class);
        $this->contribute(ProcessRemovalGuard::class, AiRouterProcessOwnership::class);
        $this->contribute(ContributedCaddySiteSource::class, AiRouterCaddySiteSource::class);
        $this->contribute(NodeFootprintArtifact::class, AiRouterFootprintArtifact::class);
        $this->contribute(ContributedPrivateHostnames::class, AiRouterPrivateHostnames::class);
        $this->contribute(DirectOperationContribution::class, AiRouterDirectOperations::class);
        $this->contribute(ContributedNodeFirewallRules::class, AiRouterTaskGuardFirewall::class);
        $this->contribute(ProcessArtifactPreset::class, CliProxyApiArtifactPreset::class);
        $this->contribute(GatewayReleaseFollowUp::class, AiRouterTaskGuardRelease::class);
    }

    public function boot(): void
    {
        // No scheduled converge: its Caddy publication used the agent's caddy.publish, which #1901 removed, so the
        // tick failed every minute. The collector converges again once its publication runs in Swamp.
        $this->commands([ConvergeAiRouterCommand::class, AiRouterTaskGuardCommand::class, AiRouterModelForwarderCommand::class, ConvergeRoutedClientsCommand::class]);
        // The routed clients of agent Nodes follow the snapshot: within a minute of a change of its providers or models, and daily as
        // the backstop (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r7-trigger).
        $this->callAfterResolving(Schedule::class, static function (Schedule $schedule): void {
            GatewaySchedule::command($schedule, 'ai-router:client-converge', uniqueFor: 300, overlapMinutes: 5, arguments: ['--changed'])->everyMinute();
        });
        $this->loadRoutesFrom(__DIR__.'/../routes/api.php');
    }
}
