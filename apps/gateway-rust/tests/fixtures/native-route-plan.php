<?php

declare(strict_types=1);

use App\Actions\Routes\CreateRouteAction;
use App\Data\Routes\CreateRouteData;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Routes\NativeRouteLanInput;
use App\Domain\Routes\NativeRouteLifecycleInput;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RoutePublication;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Certificates\FilesystemRootCertificate;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;

// Generate with APP_ENV=testing php tests/fixtures/native-route-plan.php node-package.
chdir(dirname(__DIR__, 3).'/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$kernel = $app->make(Kernel::class);
$kernel->bootstrap();
$home = sys_get_temp_dir().'/orbit-native-route-fixture-'.bin2hex(random_bytes(6));
mkdir($home, 0700);
mkdir($home.'/ca', 0700);
copy('../gateway-rust/tests/fixtures/publication-root.pem', $home.'/ca/root.pem');
file_put_contents($home.'/agent.json', json_encode([
    'commit' => str_repeat('b', 40), 'version' => '0.1.0',
    'artifacts' => ['linux-x86_64' => ['sha256' => str_repeat('a', 64)]],
], JSON_THROW_ON_ERROR));
register_shutdown_function(static function () use ($home): void {
    unlink($home.'/ca/root.pem');
    unlink($home.'/agent.json');
    rmdir($home.'/ca');
    rmdir($home);
});
config([
    'database.default' => 'sqlite',
    'database.connections.sqlite.url' => null,
    'database.connections.sqlite.database' => ':memory:',
    'orbit.home' => $home,
    'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('a', 32)),
]);
DB::purge('sqlite');
$app->instance(LeafCertificateSigner::class, new FilesystemRootCertificate($home));
$app->instance(AgentDelivery::class, new AgentDelivery($home.'/agent.json', $home));
Queue::fake();
Http::preventStrayRequests();
if ($kernel->call('migrate', ['--force' => true]) !== 0) {
    throw new RuntimeException('Fixture migration failed.');
}
$node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'fixture-dev', 'status' => 'active', 'platform' => 'linux',
    'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    'tld' => 'dev.test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-dev-key', 'ssh_host_fingerprint' => 'fixture']));
$node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
$swamp = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'fixture-swamp', 'status' => 'active', 'platform' => 'linux',
    'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit',
    'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-swamp-key']));
$swamp->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
$vpnLayout = $argv[2] ?? '';
$webRoot = $vpnLayout === 'web-root';
$proxy = $vpnLayout === 'private-proxy';
$publicWithoutIngress = $vpnLayout === 'public-without-ingress';
$clusterCheckout = $vpnLayout === 'clustered-checkout';
if ($vpnLayout === 'colocated-vpn') {
    $node->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
} elseif ($vpnLayout === 'nested-tld-vpn') {
    $swamp->forceFill(['tld' => 'sub.dev.test'])->saveQuietly();
    $swamp->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $swamp->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
}
$project = Project::query()->create(['name' => 'Route fixture', 'slug' => 'route-fixture', 'type' => $argv[1] ?? 'node-package',
    'repository_url' => 'https://github.com/example/fixture.git', 'default_branch' => 'main', 'root' => 'public']);
$instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'fixture',
    'checkout_path' => '/home/orbit/apps/route-fixture/fixture',
    'status' => $webRoot || $clusterCheckout || $publicWithoutIngress ? 'active' : 'reserved', 'source_layout' => 'checkout',
    'registration_request_id' => 'fixture-registration', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
    'selected_php_version' => ($argv[1] ?? '') === 'laravel-app' ? '8.5' : null,
    'source_is_laravel' => ($argv[1] ?? '') === 'laravel-app']);
$clustered = $clusterCheckout || in_array($vpnLayout, ['clustered', 'clustered-dns'], true);
$router = $vpn = $cluster = null;
if ($clustered) {
    $cluster = Cluster::query()->create(['name' => 'dev-fixture', 'tld' => 'dev.test', 'state' => 'active']);
    $node->forceFill(['cluster_id' => $cluster->id, 'lan_ip' => '192.0.2.9', 'instance_bridge' => '10.150.1.0/24'])->save();
    $router = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'fixture-router', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'cluster_id' => $cluster->id, 'wireguard_ip' => '10.44.0.10', 'public_ssh_host' => '10.44.0.10', 'lan_ip' => '192.0.2.10',
        'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-router-key',
    ]));
    $router->roles()->create(['role' => RoleName::Router, 'status' => 'active', 'cluster_id' => $cluster->id]);
    if (! $clusterCheckout) {
        $source = Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
            'checkout_path' => '/home/orbit/apps/route-fixture/default', 'status' => 'active', 'source_layout' => 'checkout',
            'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        ]);
        $runtime = [
            'node_id' => $node->id, 'incus_project' => 'orbit-instances', 'runtime_version' => 'fixture',
            'agent_version' => 'fixture', 'power_state' => 'stopped',
        ];
        InstanceRuntime::query()->create([...$runtime, 'instance_id' => $source->id,
            'container_name' => 'instance-'.$source->id, 'bridge_address' => '10.150.1.2']);
        InstanceRuntime::query()->create([...$runtime, 'instance_id' => $instance->id,
            'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.150.1.3',
            't3_port' => 3800, 'container_server' => 'conn', 'clone_source_instance_id' => $source->id]);
    }
    if ($argv[2] === 'clustered-dns') {
        $vpn = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'fixture-vpn', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => '10.44.0.11', 'public_ssh_host' => '10.44.0.11', 'user' => 'orbit',
            'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-vpn-key',
        ]));
        $vpn->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
    }
}

if ($clusterCheckout || $publicWithoutIngress) {
    $route = app(CreateRouteAction::class)->reserveForRouteCreate(new CreateRouteData(
        domain: 'fixture.dev.test', publication: $publicWithoutIngress ? RoutePublication::Public : RoutePublication::Private,
        instanceId: $instance->id,
    ))['route'];
} elseif ($clustered) {
    $route = app(CreateRouteAction::class)->ensureForInstance($instance, null);
} elseif ($webRoot) {
    $prior = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node->id,
        'provenance' => 'explicit', 'publication' => 'private', 'domain' => 'fixture.dev.test', 'status' => 'pending']);
    $prior->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $prior->forceFill(['status' => 'active', 'sites_published' => true])->save();
    $route = app(CreateRouteAction::class)->reserveForRouteCreate(new CreateRouteData(
        domain: 'docs.dev.test', publication: RoutePublication::Private, instanceId: $instance->id,
        webRoot: 'apps/docs/public',
    ))['route'];
} elseif ($proxy) {
    $route = app(CreateRouteAction::class)->reserveForRouteCreate(new CreateRouteData(
        domain: 'proxy.dev.test', publication: RoutePublication::Private, nodeId: $node->id, upstream: 'http://localhost:9000',
    ))['route'];
} else {
    $route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node->id,
        'provenance' => 'explicit', 'publication' => 'private',
        'domain' => $vpnLayout === 'nested-tld-vpn' ? 'fixture.sub.dev.test' : 'fixture.dev.test', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
}

$domain = $route->domain;
$sites = app(DevelopmentSiteRepository::class);
$candidate = app(NativeRouteLifecycleInput::class)->candidate($route->fresh(), false, true, false);
$previous = $sites->all();
$desired = $previous->reject(static fn (DevelopmentSite $site): bool => $site->domain === $domain)
    ->values()->merge($sites->routeSites($candidate));
$snapshot = static function ($catalog, Node $node): array {
    $render = app(NativeRoutePublicationInput::class)->snapshot($node, $catalog, true);

    return [
        'caddy' => array_diff_key($render['caddy'], ['blocks' => true]),
        'pools' => array_map(static fn ($version, string $config): array => [(string) $version, $config],
            array_keys(get_object_vars($render['php']['configurations'])), array_values(get_object_vars($render['php']['configurations']))),
        'dns' => $render['dns'],
        'certificate_scopes' => $render['certificate_scopes'],
    ];
};
$prepared = ! ($webRoot || $proxy || $clusterCheckout || $publicWithoutIngress);
$expected = app(NativeRouteAdmission::class)->capture('route.create', $route->fresh(), ['mode' => 'converge'], $node->id,
    preserveEnvironment: $prepared, preparedWorkloads: $prepared, wakePreparedWorkloads: $prepared && ! $clustered);
$workload = $expected['route_lifecycle']['workloads'][0] ?? null;
$case = ['input' => [
    'route' => $route->id, 'instance' => $proxy ? null : $instance->id, 'domain' => $domain,
    'web_root' => $route->web_root, 'laravel' => $instance->source_is_laravel,
    'before_sites' => $workload['restore']['source_access']['sites'] ?? [],
    'after_sites' => $workload['selected']['source_access']['sites'] ?? [],
    'wake' => $prepared && ! $clustered, 'serving_nodes' => $router === null ? [$node->id] : [$node->id, $router->id], 'ingress' => null,
    'before' => $snapshot($previous, $node), 'after' => $snapshot($desired, $node),
    'previous_leaf' => null, 'leaf' => $expected['certificates'][0],
    'root_certificate' => app(LeafCertificateSigner::class)->rootCertificate(),
    'ssh' => app(SwampSshExecutionInput::class)->forNode($node),
    'probe_ssh' => app(SwampSshExecutionInput::class)->forNode($swamp),
    'readonly_vpn' => $vpnLayout === 'nested-tld-vpn' ? [
        'ssh' => app(SwampSshExecutionInput::class)->forNode($swamp),
        'before' => $snapshot($previous, $swamp), 'after' => $snapshot($desired, $swamp),
    ] : null,
], 'expected' => $expected];
if ($clustered) {
    $case['input']['container'] = ! $clusterCheckout;
    $case['input']['router'] = $router->id;
    $case['input']['leaves'] = $expected['certificates'];
    $case['input']['nodes'] = array_values(array_map(static fn (Node $publication): array => [
        'before' => $snapshot($previous, $publication),
        'after' => $snapshot($desired, $publication),
        'ssh' => app(SwampSshExecutionInput::class)->forNode($publication),
        'before_scopes' => app(NativeRoutePublicationInput::class)->snapshot($publication, $previous, true)['certificate_scopes'],
        'before_lan' => app(NativeRouteLanInput::class)->forSites($publication, $previous),
        'after_lan' => app(NativeRouteLanInput::class)->forSites($publication, $desired),
    ], array_filter([$node, $router, $vpn])));
}
$output = json_encode($case, JSON_THROW_ON_ERROR);
if ($clustered) {
    // Pin the random leaf versions consistently across caller inputs and native payloads.
    $versions = [];
    foreach ($expected['certificates'] as $index => $leaf) {
        $versions[$leaf['version']] = str_pad(dechex($index + 1), 16, '0', STR_PAD_LEFT);
    }
    $output = strtr($output, $versions);
}
echo $output."\n";
