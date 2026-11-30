<?php

declare(strict_types=1);

use App\Actions\Routes\AdmitRouteOperationAction;
use App\Data\Operations\OperationData;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Instances\Deployment\InstanceDeploymentIntent;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\NativeRouteRemovalProjection;
use App\Domain\Routes\NativeRouteWorkloadPreparation;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process as ManagedProcess;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Symfony\Component\Process\Process;
use Tests\Support\ReportedNodeReads;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    // The guard reads each Node's report as readable, with the features the test's bus reports.
    app()->instance(NodeReadBus::class, new ReportedNodeReads);
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-public-root');
    app()->instance(SwampDispatch::class, new class
    {
        public function start(Operation $operation): void {}
    });
});

function destroyNode(string $name, string $address): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-key',
    ]));
}

/** @return array{Node, Node} */
function destroyFleet(): array
{
    $control = destroyNode('control', '10.44.0.2');
    $control->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = destroyNode('workload', '10.44.0.9');
    foreach (['app-dev', 'vpn'] as $role) {
        $node->roles()->create(['role' => $role, 'status' => 'active']);
    }

    return [$node, $control];
}

function destroyFixture(Node $node, string $kind, string $suffix): Route
{
    $project = $kind === 'proxy' ? null : Project::query()->create(['name' => $suffix, 'slug' => $suffix, 'type' => 'laravel-app',
        'repository_url' => 'https://github.com/example/fixture.git', 'default_branch' => 'main', 'root' => 'public', 'php_version' => '8.5']);
    $route = Route::query()->create([
        'kind' => $kind === 'proxy' ? 'custom_proxy' : 'app', 'node_id' => $node->id, 'project_id' => $project?->id,
        'domain' => $suffix.'.outside.test', 'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending',
    ]);
    $instance = null;
    if ($kind === 'proxy') {
        $route->customProxy()->create(['node_id' => $node->id, 'upstream' => 'http://127.0.0.1:8080']);
    } else {
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $suffix,
            'checkout_path' => '/apps/'.$suffix, 'selected_php_version' => '8.5', 'status' => 'source_resolved']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    }
    if ($kind === 'gone') {
        $cluster = Cluster::query()->create(['name' => 'fixture-cluster', 'tld' => 'cluster.test']);
        $node->update(['cluster_id' => $cluster->id]);
        $node->roles()->create(['role' => 'router', 'status' => 'active', 'cluster_id' => $cluster->id]);
        $route->update(['node_id' => null, 'cluster_id' => $cluster->id]);
    }
    $route->update(['status' => 'active', 'sites_published' => true]);
    if ($kind === 'active') {
        $instance->update(['status' => 'active']);
    } elseif ($kind === 'gone') {
        $instance->delete();
        $route->unsetRelation('targets');
    }

    return $route;
}

/** @param array<string,mixed> $inputs @return array<string,mixed> */
function destroyExpressions(array $inputs): array
{
    $process = new Process(['deno', 'run', '--allow-read', base_path('tests/Support/RouteDestroyExpressions.ts')], base_path('../..'));
    $process->setInput(json_encode(['inputs' => $inputs], JSON_THROW_ON_ERROR));
    $process->setTimeout(10);
    $process->mustRun();

    return json_decode($process->getOutput(), true, 512, JSON_THROW_ON_ERROR);
}

/** @return array{Operation,array<string,mixed>} */
function destroyAdmission(Route $route): array
{
    $operation = app(AdmitRouteOperationAction::class)->destroy($route);
    $operation->update(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'swamp_run_id' => 'fixture-run']]);
    $input = app(NativeRouteRemovalProjection::class)->input($operation);

    return [$operation, ['operation_id' => $operation->id, 'node_id' => $operation->node_id, 'kind' => 'route.destroy', ...$input]];
}

it('renders every instantiated destroy and child CEL expression from a real :dataset capture', function (string $kind): void {
    [$node, $control] = destroyFleet();
    $route = destroyFixture($node, $kind, $kind);
    if ($kind === 'gone') {
        expect(Instance::query()->where('project_id', $route->project_id)->exists())->toBeFalse()
            ->and($route->targets()->exists())->toBeFalse();
    }
    [$operation, $inputs] = destroyAdmission($route);
    $plan = $inputs['intent'];
    foreach ($plan['nodes'] as $connection) {
        expect($connection['control_node_id'])->toBe($control->id);
    }
    $run = destroyExpressions($inputs);
    expect($run['status'])->toBe('succeeded')
        ->and($run['expressions'])->toBeGreaterThan(20)
        ->and($run['files'])->toContain('operation-route-removal');
    if ($kind === 'proxy') {
        expect($run['files'])->toContain('route-target-retire', 'route-create-site', 'route-create-dns', 'route-dns-grace')
            ->and($run['dnsRemoved'])->toBeTrue()->and($run['siteRemoved'])->toBeTrue()
            ->and($run['certificateInputs'])->not->toBeEmpty();
        $trace = implode("\n", $run['trace']);
        expect(strpos($trace, 'route-create-dns/restart:'))->toBeLessThan(strpos($trace, 'route-dns-grace/'))
            ->and(strpos($trace, 'route-dns-grace/'))->toBeLessThan(strpos($trace, 'route-create-site/site:'));
    } else {
        expect($plan['cleanup'])->not->toBeEmpty()
            ->and($plan['retire_nodes'])->toContain($node->id)
            ->and($run['files'])->toContain('route-target-retire', 'route-certificate-remove')
            ->and($run['certificateInputs'])->not->toBeEmpty();
    }
    app(NativeRouteRemovalProjection::class)->apply($operation, [
        'run_id' => 'fixture-run', 'status' => 'succeeded', 'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => $run['steps']],
    ]);
    expect(Route::query()->find($route->id))->toBeNull();
})->with(['proxy', 'gone']);

it('retires certificates from an older captured plan without inventing a control Node', function (): void {
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'proxy', 'older-plan');
    [, $inputs] = destroyAdmission($route);
    foreach ($inputs['intent']['nodes'] as &$connection) {
        unset($connection['control_node_id']);
    }
    unset($connection);
    $run = destroyExpressions($inputs);
    foreach ($run['certificateInputs'] as $input) {
        expect(array_key_exists('control_node_id', $input))->toBeFalse();
    }
    expect($run['status'])->toBe('succeeded')
        ->and($run['files'])->toContain('route-certificate-remove')
        ->and($run['certificateInputs'])->not->toBeEmpty()
        ->and($run['trace'])->toContain('route-certificate-remove/Remove the Caddy pair:succeeded',
            'route-certificate-remove/Remove the account pair:succeeded');
});

it('captures and evaluates a public Process proxy with a genuinely cleanup-only Process Node', function (): void {
    [$ingress, $control] = destroyFleet();
    $cluster = Cluster::query()->create(['name' => 'public-process', 'state' => 'active', 'tld' => 'cluster.test']);
    $ingress->update(['cluster_id' => $cluster->id]);
    $ingress->roles()->create(['role' => 'ingress', 'status' => 'active', 'cluster_id' => $cluster->id]);
    $processNode = destroyNode('process', '10.44.0.10');
    $process = ManagedProcess::query()->create([
        'owner_type' => Node::class, 'owner_id' => $processNode->id, 'name' => 'fixture-proxy',
        'runtime' => 'docker', 'runtime_config' => ['image' => 'nginx:alpine', 'ports' => ['10.44.0.10:18080:8080/tcp']],
        'desired_state' => 'running', 'status' => 'active',
    ]);
    $route = Route::query()->create([
        'kind' => 'custom_proxy', 'cluster_id' => $cluster->id, 'domain' => 'public-process.outside.test',
        'provenance' => 'explicit', 'publication' => 'public', 'status' => 'pending',
    ]);
    $route->customProxy()->create(['node_id' => $processNode->id, 'process_id' => $process->id, 'upstream' => 'http://10.44.0.10:18080']);
    $route->update(['status' => 'active', 'sites_published' => true, 'replacement_step' => 'cleanup']);
    expect(app(DevelopmentSiteRepository::class)->all()->where('domain', $route->domain)->pluck('nodeId')->unique()->values()->all())
        ->toBe([$ingress->id]);

    [, $inputs] = destroyAdmission($route);
    $plan = $inputs['intent'];
    expect(array_column($plan['retire']['caddy'], 'node_id'))->toContain($ingress->id)->not->toContain($processNode->id)
        ->and(array_column($plan['dns'], 'node_id'))->not->toContain($processNode->id)
        ->and(array_column($plan['cleanup'], 'node_id'))->toContain($processNode->id)
        ->and($plan['nodes'][(string) $processNode->id]['host'])->toBe($processNode->wireguard_ip)
        ->and($plan['nodes'][(string) $processNode->id]['control_node_id'])->toBe($control->id);

    $run = destroyExpressions($inputs);
    $processCleanup = array_values(array_filter($run['certificateInputs'], static fn (array $input): bool => $input['node_id'] === $processNode->id));
    expect($run['status'])->toBe('succeeded')
        ->and($processCleanup)->not->toBeEmpty()
        ->and($processCleanup[0]['connection']['nodeHost'])->toBe($processNode->wireguard_ip)
        ->and($processCleanup[0]['leaf']['scope'])->toBe('route-'.$route->id)
        ->and($run['trace'])->toContain('route-certificate-remove/Remove the Caddy pair:succeeded',
            'route-certificate-remove/Remove the account pair:succeeded');
});

it('still refuses destruction of an active Instances Route before starting work', function (): void {
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'active', 'owned');
    $error = null;
    try {
        app(AdmitRouteOperationAction::class)->destroy($route);
    } catch (ResourceOperationException $failure) {
        $error = $failure;
    }
    expect($error)->toBeInstanceOf(ResourceOperationException::class)
        ->and($error?->errorCode)->toBe('route.target_conflict');
    expect(Operation::query()->where('kind', 'route.destroy')->exists())->toBeFalse();
});

it('keeps Route withdrawal and convergence inside the confirmed AppProd release boundary', function (): void {
    [$node] = destroyFleet();
    $node->roles()->where('role', 'app-dev')->update(['role' => 'app-prod']);
    $route = destroyFixture($node, 'active', 'container-origin');
    $instance = $route->targets()->firstOrFail()->instance;
    $instance->forceFill(['production_release_started_at' => now()])->save();
    expect(fn () => app(InstanceDeploymentIntent::class)->runtimeIntent($instance, $route))
        ->toThrow(ResourceOperationException::class, 'Wait for the serving production release');
    $instance->forceFill(['production_release' => ['live' => str_repeat('3', 40), 'old' => null, 'artifact' => 'sha256:'.str_repeat('4', 64)]])->save();
    expect(app(InstanceDeploymentIntent::class)->runtimeIntent($instance, $route))->toBe([null, null]);
    $input = app(NativeRouteWorkloadPreparation::class)->capture($instance, $route, $route, true);
    foreach (['prepare', 'selected', 'restore'] as $phase) {
        expect($input[$phase])->toBe(['source_access' => null, 'served_roots' => null, 'runtime' => null, 'acl' => [], 'links' => []]);
    }
});

it('records the whole-file digests the engine guards with, and builds its steps from a real capture', function (): void {
    config(['orbit.engine.kinds' => ['route.destroy']]);
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'gone', 'gone');
    $before = app(NativeRoutePublicationInput::class)->snapshot($node, app(DevelopmentSiteRepository::class)->all(), true);
    [$operation] = destroyAdmission($route);

    expect($operation->input['route_guards'][$node->id])->toMatchArray(['caddy' => hash('sha256', $before['caddy']['content']),
        'records' => hash('sha256', $before['dns']['records']), 'catalog' => RouteFileGuards::catalogDigest($before['dns']['catalog']),
        'catalog_file' => hash('sha256', $before['dns']['catalog'])]);
    $flow = app(RouteDestroyEngineFlow::class);
    $steps = array_map(static fn ($step): string => $step->name, $flow->steps($operation));
    $read = (new OperationEngineStep)->forceFill(['name' => "caddyread-{$node->id}", 'status' => 'done',
        'output' => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $before['caddy']['content']), 'uid' => 0, 'gid' => 997, 'mode' => '0640'])]);
    $account = (new OperationEngineStep)->forceFill(['name' => "account-{$node->id}", 'status' => 'done',
        'output' => json_encode(['state' => 'present', 'user' => 'orbit', 'uid' => 1000, 'gid' => 1000, 'group' => 'orbit', 'home' => '/home/orbit'])]);
    $run = new EngineRun($operation->id, ["caddyread-{$node->id}" => $read, "account-{$node->id}" => $account], 0, null);
    // The real capture removes the Route's leaf, so the Node's account is read first (account.read).
    expect($steps)->toBe(["account-{$node->id}", "identity-{$node->id}", 'dnsread-0-records', 'dnsunlink-0-records', 'dnsread-0-catalog', 'dnsunlink-0-catalog', 'dns-0', 'grace',
        "caddyread-{$node->id}", "guard-{$node->id}", "caddyunlink-{$node->id}", "withdraw-{$node->id}", "poll-{$node->id}", "leaf-{$node->id}-0", "leafhome-{$node->id}-0", "leaf-{$node->id}-1", "leafhome-{$node->id}-1", "sibling-{$node->id}"])
        ->and($flow->local($operation, "guard-{$node->id}", $run))->toBeString()
        ->and($flow->input($operation, "withdraw-{$node->id}", $run)['files'][0]['from_sha256'])->toBe(hash('sha256', $before['caddy']['content']));
});

it('persists main\'s error code and failed step through the real projection when a primitive fails', function (string $step, string $code, string $main, string $chart): void {
    config(['orbit.engine.kinds' => ['route.destroy']]);
    [$node] = destroyFleet();
    [$operation] = destroyAdmission(destroyFixture($node, 'gone', 'gone'));
    $operation->update(['state' => [...$operation->state, 'swamp_run_id' => EngineRun::runIdOf($operation->id)]]);
    $name = str_replace('{node}', (string) $node->id, $step);
    $failed = (new OperationEngineStep)->forceFill(['name' => $name, 'status' => 'failed', 'error_code' => $code, 'on_failure' => false, 'optional' => false]);

    app(RouteDestroyEngineFlow::class)->finish($operation, new EngineRun($operation->id, [$name => $failed], 0, 1));

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe($main)
        ->and($operation->failed_step)->toBe(str_replace('{node}', (string) $node->id, $chart));
})->with([
    // Parity with main, where the DNS write was one dns.publish_records step and the read, guard, write, reload and poll of the
    // Caddyfile one route.withdraw_site step: each failure inside that step persists the step's code.
    'the DNS records read' => ['dnsread-0-records', 'file.read_failed', 'private_dns.publication_failed', 'Remove private DNS-0'],
    'a DNS guard' => ['dns-0', 'owned_revision_conflict', 'private_dns.publication_failed', 'Remove private DNS-0'],
    'a dnsmasq test' => ['dns-0', 'config.validate_failed', 'private_dns.publication_failed', 'Remove private DNS-0'],
    'the grace' => ['grace', 'route.dns_grace_failed', 'route.dns_grace_failed', 'Wait the DNS grace-0'],
    'the Caddyfile read' => ['caddyread-{node}', 'file.read_failed', 'route.withdraw_failed', 'Withdraw site, remove cert-{node}'],
    'a Caddyfile changed outside the Route' => ['guard-{node}', 'owned_revision_conflict', 'route.withdraw_failed', 'Withdraw site, remove cert-{node}'],
    'a Caddyfile guard at the write' => ['withdraw-{node}', 'owned_revision_conflict', 'route.withdraw_failed', 'Withdraw site, remove cert-{node}'],
    'a Caddy reload' => ['withdraw-{node}', 'config.load_failed', 'route.withdraw_failed', 'Withdraw site, remove cert-{node}'],
    'the reload poll' => ['poll-{node}', 'http.probe_unmet', 'route.withdraw_failed', 'Withdraw site, remove cert-{node}'],
    'the sibling probe' => ['sibling-{node}', 'engine.sibling_failed', 'route.removal_check_failed', 'Check nothing is left-{node}'],
]);

it('shows a Gateway step\'s refusal message as the Operation\'s error.detail, with main\'s code and failed step', function (): void {
    config(['orbit.engine.kinds' => ['route.destroy']]);
    [$node] = destroyFleet();
    [$operation] = destroyAdmission(destroyFixture($node, 'gone', 'gone'));
    $operation->update(['state' => [...$operation->state, 'swamp_run_id' => EngineRun::runIdOf($operation->id)]]);
    // The guard's refusal as the engine records it (Engine::runLocal): its code and its message.
    $failed = (new OperationEngineStep)->forceFill(['name' => "guard-{$node->id}", 'status' => 'failed', 'error_code' => 'owned_revision_conflict',
        'error_detail' => "The Caddyfile on Node {$node->id} changed outside this Route.", 'on_failure' => false, 'optional' => false]);

    app(RouteDestroyEngineFlow::class)->finish($operation, new EngineRun($operation->id, [$failed->name => $failed], 0, 1));

    expect($operation->refresh()->error_code)->toBe('route.withdraw_failed')
        ->and($operation->failed_step)->toBe("Withdraw site, remove cert-{$node->id}")
        ->and(OperationData::fromModel($operation)->error)->toBe(['code' => 'route.withdraw_failed',
            'detail' => "The Caddyfile on Node {$node->id} changed outside this Route.", 'stderr_recorded' => true]);
});

it('records no engine digests while route.destroy is not an engine kind', function (): void {
    config(['orbit.engine.kinds' => []]);
    [$node] = destroyFleet();
    [$operation] = destroyAdmission(destroyFixture($node, 'proxy', 'proxy'));

    expect($operation->input['route_guards'])->toBe([]);
});

it('admits a Node-local private proxy, and leaves a Process proxy to Swamp, from the captured placement', function (bool $process): void {
    config(['orbit.engine.kinds' => ['route.destroy']]);
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'proxy', 'proxy');
    if ($process) {
        $managed = ManagedProcess::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'web', 'runtime' => 'docker',
            'runtime_config' => ['image' => 'nginx:alpine', 'ports' => ['127.0.0.1:8080:8080/tcp']], 'desired_state' => 'running', 'status' => 'active']);
        $route->customProxy()->update(['process_id' => $managed->id]);
    }
    [$operation] = destroyAdmission($route->refresh());

    expect($operation->input['route_private_development'])->toBe(! $process);
    if ($process) {
        expect(fn () => app(RouteDestroyEngineFlow::class)->steps($operation))->toThrow(EngineUnsupported::class);
    } else {
        expect(array_map(static fn ($step): string => $step->name, app(RouteDestroyEngineFlow::class)->steps($operation)))->toContain("withdraw-{$node->id}");
    }
})->with(['a Node-local loopback proxy' => false, 'a Process proxy' => true]);

it('keeps a private Route on the engine when an unrelated Ingress serves its cluster', function (): void {
    config(['orbit.engine.kinds' => ['route.destroy']]);
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'gone', 'gone');
    $ingress = destroyNode('ingress', '10.44.0.11');
    $ingress->update(['cluster_id' => $route->cluster_id]);
    $ingress->roles()->create(['role' => 'ingress', 'status' => 'active', 'cluster_id' => $route->cluster_id]);
    [$operation] = destroyAdmission($route->refresh());

    expect($route->cluster->ingressAssignment)->not->toBeNull()
        ->and($operation->input['route_private_development'])->toBeTrue()
        ->and(array_map(static fn ($step): string => $step->name, app(RouteDestroyEngineFlow::class)->steps($operation)))->toContain("withdraw-{$node->id}");
});

it('destroys a secondary web-root Route of an active Instance and keeps its authoritative Route', function (): void {
    [$node] = destroyFleet();
    $main = destroyFixture($node, 'active', 'live');
    $instance = $main->targets()->firstOrFail()->instance;
    $secondary = Route::query()->create(['kind' => 'app', 'node_id' => $node->id, 'project_id' => $instance->project_id, 'domain' => 'docs.live.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending', 'web_root' => 'public']);
    $secondary->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $secondary->update(['status' => 'active', 'sites_published' => true]);
    [$operation] = destroyAdmission($secondary);

    $operation = app(NativeRouteRemovalProjection::class)->apply($operation, ['status' => 'succeeded', 'error_code' => null, 'run_id' => 'fixture-run',
        'started_at' => now()->toIso8601ZuluString(), 'finished_at' => now()->toIso8601ZuluString(), 'result' => ['steps' => []]]);

    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and(Route::query()->whereKey($secondary->id)->exists())->toBeFalse()
        ->and($main->refresh()->status->value)->toBe('active')
        ->and($main->targets()->pluck('instance_id')->all())->toBe([$instance->id])
        ->and($instance->refresh()->status->value)->toBe('active');
});

it('keeps a primary Route whose Instance became active after the destroy was admitted, and fails the removal', function (): void {
    [$node] = destroyFleet();
    $route = destroyFixture($node, 'owned', 'late');
    $instance = $route->targets()->firstOrFail()->instance;
    $route->update(['status' => 'pending', 'sites_published' => false]);
    [$operation] = destroyAdmission($route);
    // The Instance's completion activates it and its primary Route, its one authoritative Route, before the removal ends.
    $route->update(['status' => 'active', 'sites_published' => true]);
    $instance->update(['status' => 'active']);

    $operation = app(NativeRouteRemovalProjection::class)->apply($operation, ['status' => 'succeeded', 'error_code' => null, 'run_id' => 'fixture-run',
        'started_at' => now()->toIso8601ZuluString(), 'finished_at' => now()->toIso8601ZuluString(), 'result' => ['steps' => []]]);

    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('route.target_conflict')
        ->and($route->refresh()->status->value)->toBe('active')
        ->and($route->targets()->pluck('instance_id')->all())->toBe([$instance->id])
        ->and($instance->refresh()->status->value)->toBe('active');
});
