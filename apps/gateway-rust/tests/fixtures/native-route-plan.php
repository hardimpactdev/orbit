<?php
declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Routes\NativeRouteLifecycleInput;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\Certificates\FilesystemRootCertificate;
use App\Models\Instance;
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
    'artifacts' => ['linux-x86_64' => ['sha256' => str_repeat('a',64)]],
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
    'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N',11).'ssh-ed25519'.pack('N',32).str_repeat("a",32)),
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
$withVpn = in_array($vpnLayout, ['vpn', 'nested-tld-vpn'], true);
if ($withVpn) {
    $swamp->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
} elseif ($vpnLayout === 'colocated-vpn') {
    $node->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
}
if ($vpnLayout === 'nested-tld-vpn') {
    $swamp->forceFill(['tld' => 'sub.dev.test'])->saveQuietly();
    $swamp->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
}
$project = Project::query()->create(['name' => 'Route fixture', 'slug' => 'route-fixture', 'type' => $argv[1] ?? 'node-package',
    'repository_url' => 'https://github.com/example/fixture.git', 'default_branch' => 'main', 'root' => 'public']);
$instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'fixture',
    'checkout_path' => '/home/orbit/apps/route-fixture/fixture', 'status' => 'reserved', 'source_layout' => 'checkout',
    'registration_request_id' => 'fixture-registration', 'branch' => 'main', 'starting_commit' => str_repeat('a',40),
    'selected_php_version' => ($argv[1] ?? '') === 'laravel-app' ? '8.5' : null,
    'source_is_laravel' => ($argv[1] ?? '') === 'laravel-app']);
$route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node->id,
    'provenance' => 'explicit', 'publication' => 'private', 'domain' => $vpnLayout === 'nested-tld-vpn' ? 'fixture.sub.dev.test' : 'fixture.dev.test', 'status' => 'pending']);
$route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);

$domain = $route->domain;
$sites = app(DevelopmentSiteRepository::class);
$candidate = app(NativeRouteLifecycleInput::class)->candidate($route->fresh(), false, true, false);
$previous = $sites->all();
$desired = $previous->reject(static fn (DevelopmentSite $site): bool => $site->domain === $domain)
    ->values()->merge($sites->routeSites($candidate));
$snapshot = static function (Node $publicationNode, $catalog): array {
    $render = app(NativeRoutePublicationInput::class)->snapshot($publicationNode, $catalog, true);
    return [
        'caddy' => array_diff_key($render['caddy'], ['blocks' => true]),
        'pools' => array_map(static fn ($version, string $config): array => [(string) $version, $config],
            array_keys(get_object_vars($render['php']['configurations'])), array_values(get_object_vars($render['php']['configurations']))),
        'dns' => $render['dns'],
        'certificate_scopes' => $render['certificate_scopes'],
    ];
};
$expected = app(NativeRouteAdmission::class)->capture('route.create', $route->fresh(), ['mode' => 'converge'], $node->id,
    preserveEnvironment: true, preparedWorkloads: true, wakePreparedWorkloads: true);
$case = ['input' => [
    'route' => $route->id, 'instance' => $instance->id, 'domain' => $domain,
    'checkout' => $instance->checkout_path, 'relative_root' => $instance->effectiveRoot(),
    'application' => $instance->applicationDirectory(), 'laravel' => $instance->source_is_laravel,
    'wake' => true, 'serving_nodes' => [$node->id], 'ingress' => null,
    'before' => $snapshot($node, $previous), 'after' => $snapshot($node, $desired),
    'previous_leaf' => null, 'leaf' => $expected['certificates'][0],
    'root_certificate' => app(LeafCertificateSigner::class)->rootCertificate(),
    'ssh' => app(SwampSshExecutionInput::class)->forNode($node),
    'probe_ssh' => app(SwampSshExecutionInput::class)->forNode($swamp),
    'readonly_vpn' => !$withVpn ? null : [
        'ssh' => app(SwampSshExecutionInput::class)->forNode($swamp),
        'before' => $snapshot($swamp, $previous), 'after' => $snapshot($swamp, $desired),
    ],
], 'expected' => $expected];
echo json_encode($case, JSON_THROW_ON_ERROR)."\n";
