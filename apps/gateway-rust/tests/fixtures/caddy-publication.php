<?php

declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Nodes\NodeRoleCertificateInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\CaddyPublicationPlan;
use App\Domain\Routes\NativeRouteCertificateInput;
use App\Domain\Routes\RouteRenderContext;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\AppDev\DevelopmentCaddyConfigRenderer;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\CaddyContributions;
use App\Infrastructure\Caddy\Build\CaddyListenerRule;
use App\Infrastructure\Caddy\Build\CaddySite;
use App\Infrastructure\Caddy\Build\ContributedCaddySiteSource;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Caddy\Build\NodeCaddySiteSource;
use App\Infrastructure\Caddy\Build\Sources\AnalyticsCaddySiteSource;
use App\Infrastructure\Caddy\Build\Sources\GatewayWebCaddySiteSource;
use App\Infrastructure\Caddy\Build\Sources\MetricsCaddySiteSource;
use App\Infrastructure\Caddy\Build\Sources\RouteCaddySiteSource;
use App\Infrastructure\Caddy\Build\Sources\WebSocketCaddySiteSource;
use App\Infrastructure\Certificates\FilesystemRootCertificate;
use App\Infrastructure\Gateway\GatewayCaddyConfigRenderer;
use App\Infrastructure\Metrics\MetricsPublicationRenderer;
use App\Infrastructure\Metrics\ServiceMetricsConfigRenderer;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

// Generate with php tests/fixtures/caddy-publication.php > tests/fixtures/caddy-publication.json.
// The Gateway reads only an in-memory database and the checked-in public test root.
$gateway = dirname(__DIR__, 3).'/gateway';
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

final readonly class PublicationFixtureSiteSource implements NodeCaddySiteSource
{
    /** @param list<CaddySite> $sites */
    public function __construct(private array $sites, private int $order) {}

    public function order(): int
    {
        return $this->order;
    }

    public function sites(Node $node): array
    {
        return $this->sites;
    }
}

$home = sys_get_temp_dir().'/orbit-publication-fixture-'.bin2hex(random_bytes(6));
mkdir($home, 0700);
mkdir($home.'/ca', 0700);
copy(__DIR__.'/publication-root.pem', $home.'/ca/root.pem');
register_shutdown_function(static function () use ($home): void {
    unlink($home.'/ca/root.pem');
    unlink($home.'/agent.json');
    rmdir($home.'/ca');
    rmdir($home);
});
$agent = str_repeat('a', 64);
file_put_contents($home.'/agent.json', json_encode([
    'commit' => str_repeat('b', 40), 'version' => '0.1.0',
    'artifacts' => ['linux-x86_64' => ['sha256' => $agent]],
], JSON_THROW_ON_ERROR));
config([
    'database.default' => 'sqlite',
    'database.connections.sqlite.url' => null,
    'database.connections.sqlite.database' => ':memory:',
    'orbit.home' => $home,
]);
DB::purge('sqlite');
$app->instance(LeafCertificateSigner::class, new FilesystemRootCertificate($home));
$app->instance(AgentDelivery::class, new AgentDelivery($home.'/agent.json', $home));

DB::unprepared(file_get_contents(__DIR__.'/caddy-publication.sql') ?: throw new RuntimeException('Missing publication database fixture'));

$origin = 'https://gateway.orbit:4443';
$renderRoutes = new RouteCaddySiteSource(new DevelopmentSiteRepository, new DevelopmentCaddyConfigRenderer($origin));
$gatewayView = ['hostname' => 'gateway.orbit', 'checkout' => '/home/orbit/orbit/apps/gateway',
    'web_root' => '/home/orbit/web', 'prepared' => false];
$metricsView = ['upstream' => '10.44.0.11', 'gateway_checkout' => $gatewayView['checkout'], 'prepared' => false];

/** @return array<string,mixed> */
function routeFacts(DevelopmentSite $site): array
{
    return [
        'node_id' => $site->nodeId, 'scope' => $site->scope, 'domain' => $site->domain,
        'checkout_path' => $site->checkoutPath, 'document_root' => $site->documentRoot,
        'php_socket' => $site->phpVersion === null ? null : $site->socketPath(),
        'production' => $site->environment === 'production', 'production_instance_id' => $site->productionInstanceId,
        'undeployed' => $site->undeployed, 'certificate_scope' => $site->certificateScope,
        'public_listener' => $site->publicListener, 'unavailable' => $site->unavailable,
        'upstreams' => $site->upstreamAddresses ?: ($site->upstreamAddress === null ? [] : [$site->upstreamAddress]),
        'local_unix_upstream' => $site->localUnixUpstream, 'local_http_upstream' => $site->localHttpUpstream,
        'managed_tls_upstream' => $site->managedTlsUpstream, 'analytics_upstream' => $site->analyticsUpstream,
        'analytics_trusted_proxies' => $site->analyticsTrustedProxies,
        'preserve_forwarded_identity' => $site->preserveForwardedIdentity, 'upstream_system_roots' => $site->upstreamSystemRoots,
        'vite_port' => $site->vitePort, 'vite_upstream' => $site->viteUpstream, 'dev_upstream' => $site->devUpstream,
        'asleep_marker' => $site->asleepMarker,
        'websocket' => $site->websocketKey === null || $site->websocketAppId === null
            ? null : ['key' => $site->websocketKey, 'app_id' => $site->websocketAppId],
    ];
}

/** @param array<string,mixed> $plan
 * @return array<string,mixed>
 */
function withoutVersions(array $plan): array
{
    $plan['leaves'] = array_map(static function (array $leaf): array {
        unset($leaf['version']);

        return $leaf;
    }, $plan['leaves']);

    return $plan;
}

$roleNode = Node::query()->findOrFail(10);
$roleCapture = app(NodeRoleCertificateInput::class);
$plans = [
    'add' => $roleCapture->capture($roleNode, RoleName::WebSocket),
    'move' => $roleCapture->capture($roleNode, RoleName::WebSocket, Node::query()->findOrFail(11)),
    'remove' => $roleCapture->capture($roleNode, RoleName::WebSocket, removing: true),
    'metrics' => $roleCapture->capture(Node::query()->findOrFail(11), RoleName::Metrics),
    'metrics_removal_while_serving' => $roleCapture->capture(Node::query()->findOrFail(11), RoleName::Metrics, removing: true),
];
$checkout = new DevelopmentSite(10, '10.44.0.10', 'app-instance-15', '/srv/apps/site', 'public', '8.5', 'checkout.orbit',
    vitePort: 5173, websocketKey: 'fixture-public-key', websocketAppId: 'fixture.app-1');
$serviceMetrics = new ServiceMetricsConfigRenderer;
$roleView = [
    'gateway' => $gatewayView, 'metrics' => [$metricsView], 'service_metrics' => '10.44.0.11',
    'websocket' => ['port' => 8080, 'gateway_address' => '10.44.0.10'], 'analytics' => true,
];
$roleSources = [
    new GatewayWebCaddySiteSource(new GatewayCaddyConfigRenderer, app(VpnSettings::class), $gatewayView['checkout'], $gatewayView['web_root']),
    new MetricsCaddySiteSource(new MetricsPublicationRenderer($metricsView['gateway_checkout'])),
    new PublicationFixtureSiteSource([new CaddySite('service-metrics', 'scrape', CaddyListenerRule::WireGuard, ['10.44.0.10'], 9103,
        $serviceMetrics->caddy('10.44.0.10', '10.44.0.11'))], 30),
    new WebSocketCaddySiteSource(port: 8080), new AnalyticsCaddySiteSource,
];

$cases = [];
$capture = static function (string $name, int $nodeId, array $sites, array $view = [], array $sources = [], ?string $plan = null, ?int $bridge = null) use (&$cases, $renderRoutes, $origin, $plans, $app): void {
    $node = Node::query()->findOrFail($nodeId);
    $routeSource = new PublicationFixtureSiteSource($renderRoutes->fromSites(collect($sites)), 40);
    $contributions = str_starts_with($name, 'analytics_tracking_') ? $app->tagged(ContributedCaddySiteSource::class) : [];
    $qualified = (new CaddyContributions($contributions))->sites($node);
    $render = static fn () => (new NodeCaddyfileRenderer([...$sources, $routeSource], $contributions))->render($node);
    $file = $plan === null ? $render() : app(RouteRenderContext::class)->renderRoleCertificates($plans[$plan], $render);
    if (! $file->buildable()) {
        throw new RuntimeException(implode("\n", $file->problems));
    }
    $cases[] = [
        'name' => $name, 'node_id' => $nodeId, 'wireguard' => $node->wireguard_ip, 'lan' => $node->lan_ip,
        'bridge' => $bridge === null ? null : "10.150.{$bridge}.1", 'ingress' => $nodeId === 10,
        'plan' => $plan, 'catalog' => [...$view, 'activation' => ['origin' => $origin, 'host' => 'gateway.orbit'],
            'routes' => array_map(routeFacts(...), $sites)],
        'expected' => CaddyPublicationPlan::input($file, $nodeId),
        ...($qualified === [] ? [] : ['contributions' => ['node_id' => $nodeId, 'sites' => $qualified]]),
    ];
};
$capture('role_current', 10, [$checkout], $roleView, $roleSources);
$capture('role_add', 10, [$checkout], $roleView, $roleSources, 'add');
DB::table('settings')->where('id', 4)->update(['value' => 'published']);
$capture('role_remove', 10, [$checkout], $roleView, $roleSources, 'remove');
DB::table('settings')->where('id', 4)->update(['value' => null]);

DB::table('settings')->insert([
    ['scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'ai_router.enabled', 'value' => '1', 'is_secret' => 0],
    ['scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'ai_router.node_id', 'value' => '10', 'is_secret' => 0],
    ['scope_type' => 'node', 'scope_id' => 10, 'key' => 'caddy.certificate.ai-router', 'value' => 'published', 'is_secret' => 0],
]);
$trackingWithExtension = new DevelopmentSite(10, '10.44.0.10', 'route-58-router', '', '', null, 'analytics.checkout.orbit',
    analyticsUpstream: '10.44.0.10:8000');
$capture('analytics_tracking_before', 10, [$checkout], $roleView, $roleSources);
$capture('analytics_tracking_after', 10, [$checkout, $trackingWithExtension], $roleView, $roleSources);

$router = new DevelopmentSite(11, '10.44.0.11', 'route-49-router', '/var/www/app/current', 'public', '8.5', 'cluster.orbit',
    upstreamAddresses: ['192.0.2.12', '10.44.0.13'], environment: 'production',
    certificateScope: 'route-49-router-hostname-change', productionPhpSocket: '/run/php/production.sock',
    preserveForwardedIdentity: true, localUnixUpstream: 'unix//run/orbit/pool.sock', upstreamSystemRoots: true,
    poolSuffix: 'docs', productionInstanceId: 16);
$public = new DevelopmentSite(11, '10.44.0.11', 'route-50-ingress', '', '', null, 'public.example',
    upstreamAddress: '10.44.0.13', publicListener: true, upstreamSystemRoots: true);
$unavailable = new DevelopmentSite(11, '10.44.0.11', 'route-52-router', '', '', null, 'unavailable.orbit', unavailable: true);
$capture('cluster_router_set', 11, [$unavailable, $public, $router]);
$capture('cluster_router_unset', 11, [$public]);

$registration = new DevelopmentSite(12, '10.44.0.12', 'app-instance-17', '/srv/reserved', 'public', null, 'registered.orbit',
    managedTlsUpstream: '10.150.12.9:443', devUpstream: '10.150.12.9', viteUpstream: '10.150.12.9:5173',
    asleepMarker: '/data/caddy/orbit/hibernation/app-instance-17.asleep');
$tracking = new DevelopmentSite(12, '10.44.0.12', 'route-57', '', '', null, 'tracking.orbit',
    analyticsUpstream: '10.44.0.10:8000', analyticsTrustedProxies: ['10.44.0.11']);
$capture('registration_reserved_domain', 12, [$tracking, $registration], bridge: 12);

$certificates = app(NativeRouteCertificateInput::class);
$leaves = [];
foreach ([$unavailable, $router, $tracking, $registration] as $site) {
    $leaf = $certificates->convergenceInput(Node::query()->findOrFail($site->nodeId), $site->certificateScope ?? $site->scope, $site->domain);
    unset($leaf['version']);
    $leaves[] = $leaf;
}
echo json_encode([
    'agent_sha256' => $agent, 'role_plans' => array_map(withoutVersions(...), $plans), 'route_leaves' => $leaves,
    'cases' => $cases,
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES)."\n";
