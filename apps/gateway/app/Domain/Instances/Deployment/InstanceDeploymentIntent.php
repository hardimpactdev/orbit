<?php

declare(strict_types=1);

namespace App\Domain\Instances\Deployment;

use App\Actions\Instances\InstanceDeploymentConfigResolver;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceSourceLayout;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\NestedFleetIntent;
use App\Domain\Instances\PhpSymbolIndex;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\ProductionPhpRuntimeIdentity;
use App\Domain\Instances\VpEnvironment\InstanceVpEnvironmentMaterial;
use App\Domain\Projects\DevelopmentDeployStep;
use App\Domain\Projects\ProjectDevelopmentDeployStepStore;
use App\Domain\Routes\RouteWebRoot;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitCommitSha;
use App\Infrastructure\Instances\ProductionApplicationPaths;
use App\Infrastructure\Instances\ProductionPhpRuntimeConfigRenderer;
use App\Infrastructure\Metrics\ServiceMetricsProjection;
use App\Infrastructure\Nodes\RemotePhpPackageManager;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use InvalidArgumentException;

/**
 * Freezes deployment intent without storing scripts, environment contents or credentials.
 *
 * @phpstan-type IntentStep array{name:string,phase:string,required:bool,timeout_seconds:int,command_digest:string}
 * @phpstan-type Intent array{variant:string,runtime_synchronous:bool,php_profile:?array<string,mixed>,projection_route_id:?int,php:bool,needs_vp:bool,php_version:?string,php_runtime:?array<string,mixed>,php_refresh:?array<string,mixed>,project_id:int,branch:string,repository:string,home:string,user:?string,relative_root:?string,application_suffix:?string,served:list<array{web_root:string,directory:string}>,shared_paths:list<string>,steps:list<IntentStep>}
 */
final readonly class InstanceDeploymentIntent
{
    public function __construct(
        private InstanceDeploymentConfigResolver $production,
        private ProjectDevelopmentDeployStepStore $development,
        private ProductionPhpRuntimeConfigRenderer $php,
        private ServiceMetricsProjection $metrics,
    ) {}

    /**
     * `$agentFolder`: as InstanceContainer::seedFiles takes it.
     *
     * @param  list<array<string, mixed>>|null  $agentFolder
     * @return array<string, mixed>
     */
    public function snapshot(Instance $instance, bool $rollback = false, ?array $agentFolder = null): array
    {
        $instance->refresh()->loadMissing(['project', 'node']);
        // An Instance that moves into a container takes no deployment until the move has ended.
        InstanceMigration::assertSettled($instance);
        if ($instance->placedOnAppDev() && ! $rollback) {
            $this->assertDevelopment($instance);
            $development = $this->development->ordered($instance->project);
            $steps = app(DevelopmentDeploySteps::class)->capture($instance->project);

            // A default Instance in a container deploys in it (docs/reference/development-containers.md#the-default-instance); its
            // commands run with the runtime folder, so it needs no Vite+ store on the Node.
            $runtime = $instance->runtime()->first();
            $container = $runtime !== null;
            // A nested-fleet default refreshes its inner fleet in the same deployment; no other deployment gets `fleet`.
            $fleet = $runtime === null ? null : app(NestedFleetIntent::class)->forDeployment($instance, $runtime);

            return [
                'variant' => $container ? 'container' : 'development', 'runtime_synchronous' => false, 'php_profile' => null, 'projection_route_id' => $instance->development_projection_pending ? $instance->authoritativeRoute()?->id : null, 'php' => false, 'steps' => $steps,
                'php_version' => null, 'php_runtime' => null, 'php_refresh' => null,
                'user' => null, 'relative_root' => null, 'application_suffix' => null, 'served' => [], 'shared_paths' => [],
                'needs_vp' => ! $container && array_any($development, static fn (DevelopmentDeployStep $step): bool => InstanceVpEnvironmentMaterial::required($step->name, $step->command)),
                'project_id' => $instance->project_id, 'node_user' => $instance->node->user,
                'protocols' => ValidatedData::stringList(config('orbit.git.checkout_protocols', ['https'])), 'branch' => $instance->project->default_branch,
                'repository' => $instance->project->repositoryUrl(), 'home' => $instance->checkout_path,
                // The container is frozen with the rest of the intent; the run adds only the pinned commit.
                // A default holds the files every clone of it needs before its seed (InstanceContainer::seedFiles).
                'container' => $runtime !== null ? self::container($instance, $runtime, $agentFolder) : null,
                ...($runtime === null ? [] : ExecutorPowerIntent::lifecycle($instance, $runtime)),
                ...($fleet === null ? [] : ['fleet' => $fleet]),
            ];
        }
        $config = $this->production->resolve($instance);
        if ($instance->production_user !== 'orbit-app-'.$instance->project_id
            || $instance->production_home !== '/home/orbit-app-'.$instance->project_id) {
            throw new ResourceOperationException('deployment_config.unavailable', 'The production account does not match this Project.', 409);
        }
        [$runtime, $refresh] = $this->runtimeIntent($instance, provisioning: ! $rollback);

        return [
            'runtime_synchronous' => false,
            'php_profile' => is_string($instance->selected_php_version) ? app(RemotePhpPackageManager::class)->runtimeInput($instance->node, $instance->selected_php_version) : null,
            'variant' => $rollback ? 'rollback' : 'production', 'projection_route_id' => null,
            'needs_vp' => ! $rollback && array_any($config->steps, static fn (DeploymentStep $step): bool => InstanceVpEnvironmentMaterial::required($step->name, $step->command)),
            'php' => is_string($instance->selected_php_version), 'php_version' => $instance->selected_php_version,
            'php_runtime' => $runtime, 'php_refresh' => $refresh,
            'project_id' => $instance->project_id, 'node_user' => $instance->node->user,
            'protocols' => ValidatedData::stringList(config('orbit.git.checkout_protocols', ['https'])), 'branch' => $config->branch,
            'repository' => $instance->project->repositoryUrl(),
            'home' => $instance->production_home, 'user' => $instance->production_user,
            'relative_root' => $instance->root ?? $instance->project->root,
            'application_suffix' => ProductionApplicationPaths::suffix($instance->root ?? $instance->project->root),
            'served' => array_map(static fn (array $application): array => [
                'web_root' => $application['web_root'], 'directory' => $application['directory'],
            ], RouteWebRoot::servedApplications($instance)),
            'shared_paths' => SharedPaths::forInstance($instance),
            'steps' => $rollback ? [] : array_map(static fn (DeploymentStep $step): array => [
                'name' => $step->name, 'phase' => $step->phase->value, 'required' => true,
                'timeout_seconds' => $step->timeoutSeconds, 'command_digest' => hash('sha256', $step->command),
            ], $config->steps),
        ];
    }

    /** @return array{array<string,mixed>|null,array<string,mixed>|null} */
    public function runtimeIntent(Instance $instance, ?Route $activating = null, bool $provisioning = false): array
    {
        if ($instance->hasProductionRelease()) {
            ProductionContainerRelease::target($instance);

            return [null, null];
        }
        if (! is_string($instance->selected_php_version)) {
            return [null, null];
        }
        $identity = $provisioning
            ? ProductionPhpRuntimeIdentity::forProvisioning($instance, $instance->selected_php_version)
            : ProductionPhpRuntimeIdentity::from($instance);
        $applications = RouteWebRoot::servedApplications($instance, $activating);
        $webRoot = $activating?->web_root;
        if (is_string($webRoot) && RouteWebRoot::poolSuffix($instance, $webRoot) !== null) {
            $directory = RouteWebRoot::relativeDirectory($webRoot);
            if (! array_any($applications, static fn (array $application): bool => $application['directory'] === $directory)) {
                $applications[] = ['web_root' => $webRoot, 'directory' => $directory, 'suffix' => substr(hash('sha256', $directory), 0, 8)];
            }
        }
        $metrics = $this->metrics->enabled($instance->node);
        $configuration = $this->php->render($identity, $metrics, applications: $applications);
        $initial = $this->php->render($identity, $metrics, initialRelease: true, applications: $applications);

        return [[
            'mode' => 'converge', 'user' => $identity->user, 'home' => $identity->home,
            'version' => $identity->version, 'marker' => $identity->marker(),
            'configuration' => ['main' => $configuration->main, 'pool' => $configuration->pool,
                'local_defaults' => $configuration->localDefaults, 'master_ini' => $configuration->masterIni,
                'unit' => $configuration->unit, 'initial_pool' => $initial->pool],
            'application' => $identity->applicationDirectory(), 'initial_application' => $identity->applicationDirectory(initialRelease: true),
        ], ['user' => $identity->user, 'home' => $identity->home, 'version' => $identity->version,
            'marker' => $identity->marker(), 'deadline_seconds' => 30]];
    }

    /** @return Intent */
    public static function admitted(Operation $operation): array
    {
        if (self::legacy($operation)) {
            throw new ResourceOperationException('deployment.interrupted', 'This deployment predates the Swamp execution contract. Reconcile it before retrying.', 409);
        }
        $data = ValidatedData::object($operation->input['deployment']);
        $variant = ValidatedData::string($data['variant']);
        if (! in_array($variant, ['development', 'container', 'production', 'rollback'], true)
            || ! is_bool($data['runtime_synchronous']) || ! is_bool($data['php']) || ! is_bool($data['needs_vp'])
            || ! is_array($data['steps']) || ! array_is_list($data['steps'])) {
            throw new InvalidArgumentException('Invalid admitted deployment intent.');
        }
        $steps = [];
        foreach ($data['steps'] as $step) {
            $step = ValidatedData::object($step);
            if (! is_bool($step['required'])) {
                throw new InvalidArgumentException('Invalid admitted deployment step.');
            }
            $steps[] = ['name' => ValidatedData::string($step['name']), 'phase' => ValidatedData::string($step['phase']),
                'required' => $step['required'], 'timeout_seconds' => ValidatedData::integer($step['timeout_seconds']),
                'command_digest' => ValidatedData::string($step['command_digest'])];
        }
        $served = [];
        $development = self::development($variant);
        if (! $development) {
            if (! is_array($data['served']) || ! array_is_list($data['served'])) {
                throw new InvalidArgumentException('Invalid admitted application roots.');
            }
            foreach ($data['served'] as $application) {
                $application = ValidatedData::object($application);
                $served[] = ['web_root' => ValidatedData::string($application['web_root']), 'directory' => ValidatedData::string($application['directory'])];
            }
        }

        return ['variant' => $variant, 'runtime_synchronous' => $data['runtime_synchronous'],
            'php_profile' => $data['php_profile'] === null ? null : ValidatedData::object($data['php_profile']), 'projection_route_id' => isset($data['projection_route_id']) ? ValidatedData::integer($data['projection_route_id']) : null, 'php' => $data['php'], 'needs_vp' => $data['needs_vp'],
            'php_version' => ValidatedData::nullableString($data['php_version'] ?? null),
            'php_runtime' => $data['php_runtime'] === null ? null : ValidatedData::object($data['php_runtime']),
            'php_refresh' => $data['php_refresh'] === null ? null : ValidatedData::object($data['php_refresh']),
            'project_id' => ValidatedData::integer($data['project_id']), 'branch' => ValidatedData::string($data['branch']),
            'repository' => ValidatedData::string($data['repository']), 'home' => ValidatedData::string($data['home']),
            'user' => $development ? null : ValidatedData::string($data['user']),
            'relative_root' => $development ? null : ValidatedData::string($data['relative_root']),
            'application_suffix' => $development ? null : ValidatedData::string($data['application_suffix']),
            'served' => $served, 'shared_paths' => $development ? [] : ValidatedData::stringList($data['shared_paths']), 'steps' => $steps];
    }

    /** A development default deploys in its checkout, or, as `container`, in its container. Neither has releases. */
    public static function development(string $variant): bool
    {
        return in_array($variant, ['development', 'container'], true);
    }

    public function assertDevelopment(Instance $instance): void
    {
        if (! $instance->placedOnAppDev() || $instance->name !== 'default'
            || $instance->status !== InstanceState::Active
            || $instance->source_layout !== InstanceSourceLayout::Checkout->value) {
            throw new ResourceOperationException('deployment_config.unavailable', 'Development deployment is available only for an active default checkout on app-dev.', 409);
        }
    }

    public static function commit(Operation $operation): ?string
    {
        $target = $operation->input['target'] ?? null;
        $commit = $operation->kind === 'instance.rollback'
            ? ((is_array($target) ? ($target['commit'] ?? null) : null) ?? $operation->input['commit'] ?? null)
            : ($operation->input['commit'] ?? null);

        return is_string($commit) && GitCommitSha::isValid($commit) ? $commit : null;
    }

    public static function legacy(Operation $operation): bool
    {
        return ! is_array($operation->input['deployment'] ?? null);
    }

    /** Stable across retries and ordered by admission time for the agent's retention policy. */
    public static function releaseName(Operation $operation): string
    {
        $created = $operation->created_at ?? throw new InvalidArgumentException('An admitted Operation needs a creation time.');

        return $created->toImmutable()->utc()->format('YmdHis').'-op-'.sprintf('%020d', $operation->id);
    }

    /**
     * The container as the deployment runs it. A default also holds the files every clone of it needs before its seed
     * (InstanceContainer::seedFiles), and its seed records the digest of the services part it holds (InstanceContainer::servicesDigest).
     * A Laravel default on an app-dev Node prepares its PHP symbol index before the seed (PhpSymbolIndex). `$agentFolder`: as
     * InstanceContainer::seedFiles takes it.
     *
     * @param  list<array<string, mixed>>|null  $agentFolder
     * @return array<string, mixed>
     */
    public static function container(Instance $instance, InstanceRuntime $runtime, ?array $agentFolder = null): array
    {
        $container = app(InstanceContainer::class)->intent($instance, $runtime);
        if ($instance->name !== DefaultInstanceName::Name) {
            return $container;
        }

        // The mail sockets' wants links too: the default holds them, and its seed's manifest records them for each clone.
        return [...$container, 'seed_files' => [...app(InstanceContainer::class)->seedFiles($instance, $runtime, $agentFolder),
            ...InstanceContainer::mailWantsLinks(is_array($container['mail_units'] ?? null) ? array_values($container['mail_units']) : [])],
            'services_digest' => InstanceContainer::servicesDigest($container),
            ...(($index = PhpSymbolIndex::intent($instance)) === null ? [] : ['php_index' => $index])];
    }
}
