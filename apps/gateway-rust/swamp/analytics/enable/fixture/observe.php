<?php

declare(strict_types=1);

use App\Domain\Analytics\AnalyticsStatsKeyStore;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\CaddySiteCertificates;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

function requireObservation(bool $matches, string $check): void
{
    if (! $matches) {
        fwrite(STDERR, "analytics fixture: {$check}\n");
        exit(1);
    }
}

function gateway(string $path, string $method = 'GET', array $input = [], ?string $key = null): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(6)
        ->withOptions(['verify' => getenv('ORBIT_HOME').'/ca/root.pem', 'proxy' => '']);
    if ($key !== null) {
        $request = $request->withHeader('Idempotency-Key', $key)->withBody(json_encode($input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://gateway.orbit/api/v1/'.$path);
}

function tlsRequest(string $base): PendingRequest
{
    return Http::withoutRedirecting()->timeout(6)->withOptions(['verify' => "$base/orbit/ca/root.pem", 'proxy' => '']);
}

try {
    [, $mode, $base] = $argv;
    $address = getenv('GATEWAY_ADDRESS');
    requireObservation(preg_match('#\A/home/orbit/analytics-enable-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && $address === '10.44.0.1', 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($mode === 'seed') {
        [$type, $key] = explode(' ', trim((string) file_get_contents("$base/host.pub")));
        $pin = base64_decode($key, true);
        requireObservation($type === 'ssh-ed25519' && is_string($pin) && $pin !== '', 'host-key');
        $cluster = Cluster::query()->create(['name' => 'analytics-proof', 'tld' => 'fixture.test']);
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'cluster_id' => $cluster->id,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '='),
        ]));
        foreach (['gateway', 'swamp', 'app-dev', 'analytics'] as $role) {
            $node->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $node->roles()->create(['role' => 'router', 'status' => 'active', 'cluster_id' => $cluster->id]);
        app(CaddySiteCertificates::class)->record($node->id, 'analytics');
        $project = Project::query()->create(['name' => 'Analytics', 'slug' => 'analytics', 'type' => 'generic',
            'repository_url' => 'https://example.invalid/fixture.git', 'default_branch' => 'main', 'root' => 'public']);
        mkdir("$base/shop/public", 0755, recursive: true);
        chmod("$base/shop", 0755);
        chmod("$base/shop/public", 0755);
        file_put_contents("$base/shop/public/proof.txt", "original fixture route\n");
        chmod("$base/shop/public/proof.txt", 0644);
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'shop',
            'checkout_path' => "$base/shop", 'status' => 'source_resolved', 'source_is_laravel' => false]);
        $route = Route::query()->create(['project_id' => $project->id, 'cluster_id' => $cluster->id, 'domain' => 'shop.fixture.test',
            'kind' => 'app', 'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);
        $instance->update(['status' => 'active']);
        $environment = parse_ini_file("$base/provider.env", scanner_mode: INI_SCANNER_RAW);
        requireObservation(is_array($environment) && isset($environment['FIXTURE_EMAIL'], $environment['FIXTURE_PASSWORD'], $environment['FIXTURE_STATS_KEY']), 'provider-settings');
        $settings = app(SettingRepository::class);
        $scope = new SettingScope(SettingScopeType::Gateway);
        $settings->put($scope, 'ai_router.enabled', '1');
        $settings->put($scope, 'ai_router.node_id', (string) $node->id);
        app(CaddySiteCertificates::class)->record($node->id, 'ai-router');
        $settings->put($scope, 'analytics.management_email', $environment['FIXTURE_EMAIL']);
        $settings->put($scope, 'analytics.management_password', $environment['FIXTURE_PASSWORD'], SettingValueProtection::Secret);
        app(AnalyticsStatsKeyStore::class)->put($environment['FIXTURE_STATS_KEY']);
        $site = collect(app(DevelopmentSiteRepository::class)->routeSites($route->fresh()))->firstWhere('domain', 'shop.fixture.test');
        requireObservation($site !== null, 'original-route-site');
        file_put_contents("$base/shop-scope", $site->certificateScope ?? $site->scope);
        $rendered = app(NodeCaddyfileRenderer::class)->render($node);
        requireObservation($node->id === 1 && $rendered->buildable(), 'base-caddy');
        echo $rendered->content;
        exit;
    }
    if ($mode === 'executor-keys') {
        $signing = sodium_crypto_sign_keypair();
        $seed = NatsCredentials::newSeed();
        file_put_contents("$base/keys/account", $seed);
        file_put_contents("$base/keys/gateway", NatsCredentials::userSeed($seed, 'gateway'));
        file_put_contents("$base/keys/signing", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/public", base64_encode(sodium_crypto_sign_publickey($signing)));
        exit;
    }
    if ($mode === 'nats-config') {
        echo str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config());
        exit;
    }
    if ($mode === 'swamp-ready') {
        $client = StreamWebSocketClient::forSwamp();
        $address = config('swamp.address');
        $ca = config('swamp.ca_path');
        $token = config('swamp.run_token');
        requireObservation(is_string($address) && $address !== '' && is_string($ca) && is_readable($ca)
            && is_string($token) && $token !== '', 'swamp-connection-input');
        try {
            $client->connect(new WebSocketEndpoint($address, 443, 'swamp.orbit', '/', $ca, $token), 5);
        } catch (Throwable $failure) {
            $code = $failure->getCode();
            requireObservation(false, 'swamp-websocket-'.(is_int($code) ? $code : 0));
        } finally {
            $client->close();
        }
        exit;
    }

    if ($mode === 'executor-ready') {
        $bus = app(EngineBus::class);
        $bus->ensureNode(1);
        $deadline = hrtime(true) + 15_000_000_000;
        do {
            if ($bus->supportsNodePlan(1, ['account.read', 'file.read', 'file.ensure', 'tls.ensure_csr', 'ca.trust.ensure', 'config.apply'],
                [RouteEngineFlow::CsrFeature, 'config.caddy_staged_publication'])) {
                exit;
            }
            usleep(300_000);
        } while (hrtime(true) < $deadline);
        requireObservation(false, 'executor-capabilities');
    }

    $owner = $argv[3] ?? '';
    requireObservation($mode === 'enable' && in_array($owner, ['stock-php', 'rust'], true), 'owner');
    $instance = Instance::query()->sole();
    $routePath = 'instances/'.$instance->id.'/analytics';
    $application = 'https://shop.fixture.test/proof.txt';
    $tracking = 'https://analytics.shop.fixture.test';
    $original = tlsRequest($base)->get($application);
    requireObservation($original->ok() && $original->body() === "original fixture route\n", 'original-route-before');
    $key = 'analytics-enable-private';
    $started = hrtime(true);
    $first = gateway($routePath, 'POST', [], $key);
    $id = $first->json('data.id');
    if ($first->status() !== 202 && is_string($code = $first->json('error.code'))
        && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $code)) {
        fwrite(STDERR, 'analytics fixture: admission-'.$code.PHP_EOL);
    }
    requireObservation($first->status() === 202 && is_int($id), 'ordinary-admission');
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), 'worker-owner');
    $deadline = hrtime(true) + 220_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(650_000);
        $operation->refresh();
    }
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'analytics fixture: '.$operation->error_code.PHP_EOL);
    }
    $terminal = gateway('operations/'.$id);
    $expected = ['ready' => true, 'enabled' => true, 'readable' => true, 'domain' => 'shop.fixture.test', 'timezone' => 'Europe/Amsterdam'];
    requireObservation($terminal->ok() && $terminal->json('data.status') === 'succeeded' && $terminal->json('data.result') === $expected, 'ordinary-terminal');
    $replay = gateway($routePath, 'POST', [], $key);
    requireObservation($replay->accepted() && $replay->json('data.id') === $id && Operation::query()->where('kind', 'analytics.enable')->count() === 1, 'same-operation');
    $placement = Route::query()->where('domain', 'analytics.shop.fixture.test')->sole();
    requireObservation($placement->status->value === 'active' && $placement->publication->value === 'private'
        && $placement->analyticsTracking?->instance_id === $instance->id, 'private-placement');
    requireObservation($operation->lock_key === null && ! DB::table('route_publication_holds')->where('operation_id', $id)->exists(), 'fences-released');
    $script = tlsRequest($base)->get("$tracking/js/script.js");
    requireObservation($script->ok() && str_contains($script->header('Content-Type'), 'javascript') && $script->body() !== '', 'tracking-script');
    requireObservation(tlsRequest($base)->get($tracking)->notFound(), 'tracking-paths');
    requireObservation(tlsRequest($base)->get($application)->body() === $original->body(), 'original-route-after');
    $statsKey = app(AnalyticsStatsKeyStore::class)->get();
    requireObservation(is_string($statsKey), 'stats-key');
    $stats = tlsRequest($base)->withToken($statsKey)->post('https://analytics.orbit/api/v2/query', [
        'site_id' => 'shop.fixture.test', 'metrics' => ['visitors'], 'date_range' => '7d',
    ]);
    requireObservation($stats->ok() && is_array($stats->json('results')), 'provider-stats');
    $private = parse_ini_file("$base/provider.env", scanner_mode: INI_SCANNER_RAW);
    foreach ([$private['FIXTURE_PASSWORD'], $private['FIXTURE_STATS_KEY']] as $value) {
        requireObservation(! str_contains($terminal->body(), $value), 'public-redaction');
    }
    echo json_encode(['owner' => $owner, 'status' => 'succeeded', 'http_status' => 202, 'result' => $expected,
        'run_id' => $operation->state['swamp_run_id'], 'tracking_script_sha256' => hash('sha256', $script->body()),
        'dashboard_private' => true, 'same_receipt' => true, 'fences_released' => true, 'provider_stats_verified' => true,
        'original_route_unchanged' => true, 'public_outputs_redacted' => true,
        'engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6)], JSON_THROW_ON_ERROR);
} catch (Throwable $failure) {
    fwrite(STDERR, 'analytics fixture: exception-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
