<?php

declare(strict_types=1);

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Projects\ProjectType;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Routes\RouteWebRootCommands;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\UpdateRouteRequest;
use App\Infrastructure\Routes\RustRouteUpdatePlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A Node with these roles under a fixed ID, as the plan names it. */
function updateAdmissionNode(int $id, array $roles): Node
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->forceCreate(['id' => $id, 'name' => "node-{$id}", 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => "10.44.0.{$id}", 'public_ssh_host' => "10.44.0.{$id}", 'user' => 'orbit']));
    foreach ($roles as $role) {
        $node->roles()->create(['role' => $role, 'status' => 'active']);
    }

    return $node;
}

/** A Route on app-dev Node `$site` renamed old.orbit → new.orbit, its private DNS on VPN Node 1, as NativeRouteUpdatePlan admits it. */
function updateAdmissionIntent(int $site = 3, array $phase = []): array
{
    $leaf = ['node_id' => $site, 'scope' => 'app-instance-7', 'domain' => 'new.orbit', 'user' => 'orbit', 'target' => 'versions/0123456789abcdef',
        'directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef', 'current' => '/etc/caddy/orbit-certificates/app-instance-7/current'];
    $lists = static fn (string $caddy, array $indexes): array => [...['acl' => [], 'links' => [], 'php_files' => [], 'php_tests' => [], 'php_reloads' => [], 'url_lines' => [],
        'env_files' => [], 'lan' => [], 'caddy' => [['node_id' => $site, 'content' => $caddy]]], ...$phase, 'leaves' => [$leaf], 'nodes' => [(string) $site => ['account' => 'orbit']],
        'leaf_indexes' => $indexes, 'trust' => [], 'root_certificate' => "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n", 'site_nodes' => [$site]];

    return ['route_id' => 9, 'result_route_id' => 10, 'mode' => 'replace_domain', 'effectful' => true, 'public_activated' => false,
        'before' => ['publication' => 'private'], 'selected' => ['publication' => 'private', 'web_root' => null],
        'dns_guards' => [1 => ['records' => str_repeat('a', 64), 'catalog' => str_repeat('b', 64), 'catalog_file' => str_repeat('c', 64)]],
        'plan' => ['leaves' => [$leaf], 'leaf_indexes' => [0], 'nodes' => [(string) $site => ['account' => 'orbit']], 'probes' => [], 'ingress' => [], 'ingress_ports' => [],
            'dns' => [['node_id' => 1, 'records' => "address=/new.orbit/10.44.0.{$site}\n", 'catalog' => "{}\n"]], 'grace' => [['seconds' => 31]],
            'publish' => $lists("old.orbit {\n}\nnew.orbit {\n}\n", [0]), 'app_url' => [...$lists('', []), 'caddy' => []],
            'retire' => $lists("new.orbit {\n}\n", []), 'cleanup' => [['node_id' => $site, 'leaf' => ['user' => 'orbit', 'scope' => 'app-instance-7-old']]],
            'lan_absent' => [], 'retire_nodes' => [$site], 'edge_nodes' => []]];
}

/**
 * Route old.orbit and its reserved replacement new.orbit, to one Instance on Node `$node`.
 *
 * @return array{Route, Route}
 */
function updateAdmissionRoutes(int $node = 3): array
{
    $project = Project::query()->create(['name' => 'Shop', 'slug' => 'shop', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/example/shop.git',
        'default_branch' => 'main', 'root' => 'public']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node, 'name' => 'shop', 'checkout_path' => '/home/orbit/apps/shop', 'status' => 'active',
        'source_layout' => 'worktree', 'root' => 'public', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40)]);
    $route = static fn (string $domain, array $extra = []): Route => Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node,
        'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending', ...$extra]);
    $old = $route('old.orbit');
    $old->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $old->update(['status' => 'active', 'sites_published' => true]);
    $new = $route('new.orbit', ['replaces_route_id' => $old->id, 'replacement_step' => RouteReplacementStep::Reserved]);
    $new->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $old->update(['replaced_by_route_id' => $new->id]);
    $new->update(['status' => 'activating']);

    return [$old, $new];
}

/** An update of old.orbit to new.orbit (updateAdmissionRoutes, made on Node 3 unless a test made them first). */
function updateAdmissionOperation(array $intent, array $input = []): Operation
{
    $old = Route::query()->where('domain', 'old.orbit')->first();
    [$old, $new] = $old === null ? updateAdmissionRoutes() : [$old, Route::query()->where('domain', 'new.orbit')->firstOrFail()];

    return Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Queued, 'target_type' => 'route', 'target_id' => $old->id, 'node_id' => null,
        'input' => ['route_update' => [...$intent, 'route_id' => $old->id, 'result_route_id' => $new->id, 'analytics_changes' => []], 'execution_secrets' => [], ...$input], 'state' => []]);
}

/** @param  list<string>  $actions */
function updateAdmissionBus(array $actions = [], array $features = ['tls.csr_input']): void
{
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('nodeActions')->andReturn($actions !== [] ? $actions : ['tls.ensure_csr', 'account.read', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply',
        'systemd.unit.ensure', 'ca.trust.ensure', 'http.probe']);
    $bus->shouldReceive('nodeFeatures')->andReturn($features);
    app()->instance(MachineBus::class, $bus);
}

beforeEach(function (): void {
    config(['orbit.engine.kinds' => ['route.update']]);
    updateAdmissionNode(3, [RoleName::AppDev]);
    updateAdmissionNode(1, [RoleName::Gateway, RoleName::Vpn]);
    updateAdmissionBus();
    $this->routes = fn (Operation $operation): bool => app(EngineKinds::class)->routes($operation);
});

it('runs a development Route\'s DNS-moving domain change on the engine when every condition holds', function (): void {
    expect(($this->routes)(updateAdmissionOperation(updateAdmissionIntent())))->toBeTrue();
});

it('keeps a domain change on Swamp when one production or Node condition fails', function (Closure $operation): void {
    expect(($this->routes)($operation()))->toBeFalse();
})->with([
    'an app-prod site Node' => [fn () => updateAdmissionOperation(updateAdmissionIntent(updateAdmissionNode(4, [RoleName::AppProd])->id))],
    'an unclassified site Node' => [fn () => updateAdmissionOperation(updateAdmissionIntent(updateAdmissionNode(5, [])->id))],
    'a DNS Node without the vpn role' => [function () {
        updateAdmissionNode(6, [RoleName::AppProd]);
        $intent = updateAdmissionIntent();
        $intent['plan']['dns'][0]['node_id'] = 6;
        $intent['dns_guards'] = [6 => $intent['dns_guards'][1]];

        return updateAdmissionOperation($intent);
    }],
    'production control' => [fn () => updateAdmissionOperation(updateAdmissionIntent(), ['production_control' => ['instance_id' => 7, 'release' => 'current']])],
    'a production placement in the intent' => [fn () => updateAdmissionOperation([...updateAdmissionIntent(), 'workloads' => [['node_id' => 3, 'production' => true]]])],
    'a Node without account.read' => [function () {
        updateAdmissionBus(['tls.ensure_csr', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply', 'systemd.unit.ensure', 'ca.trust.ensure', 'http.probe']);

        return updateAdmissionOperation(updateAdmissionIntent());
    }],
    'a VPN Node without the host primitives' => [function () {
        // An executor before the primitives on the VPN Node alone: the DNS step's reads and write need them there.
        $bus = Mockery::mock(MachineBus::class);
        $bus->shouldReceive('nodeActions')->andReturnUsing(static fn (int $node): array => $node === 1 ? ['tls.ensure_csr']
            : ['tls.ensure_csr', 'account.read', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply', 'systemd.unit.ensure', 'ca.trust.ensure', 'http.probe']);
        $bus->shouldReceive('nodeFeatures')->andReturn(['tls.csr_input']);
        app()->instance(MachineBus::class, $bus);

        return updateAdmissionOperation(updateAdmissionIntent());
    }],
    'a DNS move without the captured catalog bytes' => [function () {
        $intent = updateAdmissionIntent();
        unset($intent['dns_guards'][1]['catalog_file']);

        return updateAdmissionOperation($intent);
    }],
    'a Node without http.probe' => [function () {
        updateAdmissionBus(['tls.ensure_csr', 'account.read', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply', 'systemd.unit.ensure', 'ca.trust.ensure']);

        return updateAdmissionOperation(updateAdmissionIntent());
    }],
    'Caddy access rows without posix.acl.tree' => [function () {
        updateAdmissionBus(['tls.ensure_csr', 'account.read', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply', 'systemd.unit.ensure', 'ca.trust.ensure', 'http.probe', 'posix.acl.ensure']);

        return updateAdmissionOperation(updateAdmissionIntent(3, ['acl' => RouteWebRootCommands::access(3, ['user' => 'orbit', 'sites' => [['checkout' => '/home/orbit/apps/shop',
            'relative_root' => 'public', 'application' => '/home/orbit/apps/shop']]], (new Instance)->forceFill(['source_is_laravel' => true]))]));
    }],
]);

it('keeps a domain change of a Route to an Instance outside development on Swamp', function (): void {
    updateAdmissionRoutes(updateAdmissionNode(4, [RoleName::AppProd])->id);

    expect(($this->routes)(updateAdmissionOperation(updateAdmissionIntent())))->toBeFalse();
});

it('holds every Node the update reads or writes, the VPN Node with DNS work alone included', function (): void {
    expect(RoutePublicationHolds::nodes(updateAdmissionOperation(updateAdmissionIntent())))->toBe([1, 3]);
});

it('persists main\'s public code for each failed step, a guard conflict included', function (string $step, string $code, string $persisted): void {
    $operation = updateAdmissionOperation(updateAdmissionIntent());
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'engine-'.$operation->id]])->save();
    $failed = (new OperationEngineStep)->forceFill(['name' => $step, 'status' => 'failed', 'error_code' => $code, 'on_failure' => false, 'optional' => false]);
    $cutover = (new OperationEngineStep)->forceFill(['name' => 'cutover', 'status' => str_starts_with($step, 'withdraw-') || str_starts_with($step, 'final-') ? 'done' : 'pending']);

    app(RouteUpdateEngineFlow::class)->finish($operation, new EngineRun($operation->id, [$step => $failed, 'cutover' => $cutover], 0, 1));

    expect($operation->fresh()->error_code)->toBe($persisted);
})->with([
    'a publish write' => ['site-3-cert-0', 'file.ensure_failed', 'route.publish_failed'],
    'a guarded publish Caddyfile' => ['site-3-caddy', 'owned_revision_conflict', 'route.publish_failed'],
    'a dnsmasq check' => ['dns-0', 'config.validate_failed', 'private_dns.publication_failed'],
    'a DNS read' => ['dns-0-read-records', 'file.read_failed', 'private_dns.publication_failed'],
    'a guarded catalog' => ['dns-0', 'owned_revision_conflict', 'private_dns.publication_failed'],
    'the lasting Caddyfile' => ['final-3-caddy', 'config.validate_failed', 'route.withdraw_failed'],
    'a leaf removal' => ['withdraw-3-leaf-0', 'file.ensure_failed', 'route.withdraw_failed'],
    'the admin read-back' => ['withdraw-3-check', 'http.probe_unmet', 'route.withdraw_failed'],
    'a sibling Route changed the lasting Caddyfile' => ['withdraw-3-caddy', 'owned_revision_conflict', 'route.withdraw_failed'],
]);

it('keeps an existing Swamp chain with PHP when the Rust selector is enabled', function (): void {
    [$old] = updateAdmissionRoutes();
    updateAdmissionOperation(updateAdmissionIntent())->update([
        'status' => OperationStatus::Failed, 'state' => ['swamp_run_id' => 'previous-native-run'],
    ]);
    $request = new UpdateRouteRequest;
    $request->setValidator(app('validator')->make(['domain' => 'new.orbit'], ['domain' => ['string']]));

    expect(app(RustRouteUpdatePlan::class)->capture($request, $old->id))->toBeNull();
    RustRouteUpdatePlan::assertPhpOwner($old);
});

it('resumes the Rust cutover with the stored signature and refuses ambiguous later publication', function (): void {
    [$old, $replacement] = updateAdmissionRoutes();
    $old->update(['status' => 'retiring']);
    $replacement->update(['status' => 'active']);
    $intent = updateAdmissionIntent();
    $intent['plan']['r3'] = ['prior_sha256' => str_repeat('a', 64), 'resume' => false];
    $operation = updateAdmissionOperation($intent, ['domain' => 'new.orbit', 'execution_secrets' => []]);
    $operation->update(['status' => OperationStatus::Failed, 'state' => ['engine' => ['owner' => 'rust']]]);
    $pem = "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n";
    foreach ([
        ['site-3-caddy', 'config.apply', 3, 1, 'done', null, '1'],
        ['sign-0', 'certificate.sign', 0, 0, 'done', null, $pem],
        ['cutover', 'route.cutover', 0, 0, 'done', null, 'cutover'],
        ['final-3-caddy', 'config.apply', 3, 1, 'failed', 'config.load_failed', null],
    ] as [$name, $action, $node, $sends, $status, $error, $output]) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'action' => $action,
            'node_id' => $node, 'target' => (string) $node, 'after' => [], 'sends' => $sends, 'status' => $status,
            'error_code' => $error, 'output' => $output, 'budget_ms' => 1000, 'resend_ms' => 500]);
    }
    $request = new UpdateRouteRequest;
    $request->setValidator(app('validator')->make(['domain' => 'new.orbit'], ['domain' => ['string']]));
    $capture = app(RustRouteUpdatePlan::class);
    $resumed = $capture->capture($request, $old->id);
    expect($resumed['retry_of'])->toBe($operation->id)
        ->and($resumed['plan']['route_update']['plan']['r3'])->toMatchArray([
            'resume' => true, 'site_promoted' => true, 'final_promoted' => true, 'signatures' => [$pem],
        ]);
    expect(fn () => RustRouteUpdatePlan::assertPhpOwner($old))
        ->toThrow(ResourceOperationException::class);

    OperationEngineStep::query()->where('name', 'final-3-caddy')->update(['error_code' => 'engine.step_budget_exceeded']);
    expect(fn () => $capture->capture($request, $old->id))->toThrow(ResourceOperationException::class);
});
