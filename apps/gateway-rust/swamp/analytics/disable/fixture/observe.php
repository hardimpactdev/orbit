<?php

declare(strict_types=1);

use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\AppDev\DevelopmentDnsConfigRenderer;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\CaddySiteCertificates;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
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
use Illuminate\Database\Query\Builder;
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

function tlsRequest(string $base): PendingRequest
{
    return Http::withoutRedirecting()->timeout(6)->withOptions(['verify' => "$base/orbit/ca/root.pem", 'proxy' => '']);
}

function gatewayClient(string $base): PendingRequest
{
    return tlsRequest($base)->acceptJson();
}

function gateway(string $path, string $method = 'GET', array $input = [], ?string $key = null): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(6)
        ->withOptions(['verify' => getenv('ORBIT_HOME').'/ca/root.pem', 'proxy' => '']);
    if ($key !== null) {
        $request = $request->withHeader('Idempotency-Key', $key);
    }
    if ($input !== []) {
        $request = $request->withBody(json_encode((object) $input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://gateway.orbit/api/v1/'.$path);
}

function analyticsActivities(): Builder
{
    return DB::table('activity_log')->where('command', 'instance:analytics:disable');
}

function mcpDisable(string $base, int $instance, array $fields, string $address): Response
{
    return gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $address]])
        ->post('https://gateway.orbit/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
            'params' => ['name' => 'instance-analytics-disable', 'arguments' => ['instance' => $instance, ...$fields]]]);
}

function dnsDigests(): array
{
    $renderer = app(DevelopmentDnsConfigRenderer::class);
    $catalog = json_encode(['requesters' => $renderer->registeredRequesters(), ...$renderer->catalog()->toPublished()],
        JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

    return [hash('sha256', $renderer->render()), hash('sha256', $catalog)];
}

function observeEvents(string $base, int $operation, int $recordOnlyOperation, array $requests): array
{
    $deadline = microtime(true) + 10;
    $read = static function () use ($base): array {
        return array_values(array_filter(array_map(static fn (string $line): mixed => json_decode($line, true),
            @file("$base/reverb-events.jsonl", FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) ?: []), is_array(...)));
    };
    do {
        $frames = $read();
        $terminal = array_filter($frames, static fn (array $frame): bool => $frame['channel'] === "private-operation.$operation" && ($frame['payload']['data']['status'] ?? null) === 'succeeded');
        $last = end($requests);
        $finished = array_filter($frames, static fn (array $frame): bool => $frame['event'] === 'activity.updated'
            && ($frame['payload']['data']['request_id'] ?? null) === $last);
        if ($terminal !== [] && $finished !== []) {
            break;
        }
        usleep(100_000);
    } while (microtime(true) < $deadline);

    $lifecycle = [];
    $activities = [];
    $sequences = [];
    foreach ($frames as $frame) {
        $event = $frame['event'];
        $channel = $frame['channel'];
        $data = $frame['payload']['data'];
        requireObservation($frame['payload']['type'] === $event, 'reverb-envelope');
        if (str_starts_with($event, 'operation.')) {
            requireObservation($data['kind'] === 'analytics.disable', 'reverb-operation-kind');
            $opId = $data['id'];
            $seqKey = $channel.':'.$opId;
            requireObservation($data['sequence'] >= ($sequences[$seqKey] ?? 0), 'reverb-operation-order');
            $sequences[$seqKey] = $data['sequence'];
            if (($lifecycle[$seqKey][array_key_last($lifecycle[$seqKey] ?? [])] ?? null) !== $data['status']) {
                $lifecycle[$seqKey][] = $data['status'];
            }
        } else {
            $request = array_search($data['request_id'], $requests, true);
            if ($request !== false) {
                foreach (['id', 'request_id', 'duration_ms', 'occurred_at'] as $field) {
                    unset($data[$field]);
                }
                $activities[$request][] = [$event, $data];
            }
        }
    }
    requireObservation(($lifecycle["private-orbit:$operation"] ?? []) === ['queued', 'running', 'succeeded']
        && ($lifecycle["private-operation.$operation:$operation"][array_key_last($lifecycle["private-operation.$operation:$operation"] ?? [])] ?? null) === 'succeeded', 'reverb-operation-terminal');
    requireObservation(($lifecycle["private-orbit:$recordOnlyOperation"] ?? []) === ['queued', 'succeeded'], 'reverb-record-only-terminal');
    foreach ($requests as $label => $_) {
        requireObservation(array_column($activities[$label] ?? [], 0) === ['activity.created', 'activity.updated'],
            'reverb-activity-'.$label);
    }

    return [
        'operation' => $lifecycle["private-orbit:$operation"],
        'record_only' => $lifecycle["private-orbit:$recordOnlyOperation"],
        'activity' => $activities,
    ];
}

try {
    [, $mode, $base] = $argv;
    $address = getenv('GATEWAY_ADDRESS');
    requireObservation(preg_match('#\A/home/orbit/analytics-disable-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && $address === '10.44.0.1', 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($mode === 'reverb-heartbeat') {
        DB::table('websocket_runtimes')->where('state', 'serving')->where('required', true)->update(['reported_at' => now()]);
        exit;
    }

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
        foreach (['gateway', 'swamp', 'app-dev', 'analytics', 'vpn'] as $role) {
            $node->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $node->roles()->create(['role' => 'router', 'status' => 'active', 'cluster_id' => $cluster->id]);
        app(CaddySiteCertificates::class)->record($node->id, 'analytics');
        foreach (['10.44.0.3' => 'active', '10.44.0.5' => 'failed'] as $peer => $status) {
            Node::withoutEvents(fn (): Node => Node::query()->create([
                'name' => 'peer-'.substr($peer, -1), 'wireguard_ip' => $peer, 'public_ssh_host' => $peer,
                'platform' => 'linux', 'architecture' => 'x86_64', 'status' => $status, 'user' => 'orbit',
            ]));
        }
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
        $tracking = Route::query()->create(['cluster_id' => $cluster->id, 'domain' => 'analytics.shop.fixture.test',
            'kind' => 'analytics_tracking', 'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
        $tracking->analyticsTracking()->create(['instance_id' => $instance->id]);
        $tracking->update(['status' => 'active', 'sites_published' => true]);
        mkdir("$base/detached/public", 0755, recursive: true);
        chmod("$base/detached", 0755);
        chmod("$base/detached/public", 0755);
        $detached = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'detached',
            'checkout_path' => "$base/detached", 'status' => 'source_resolved', 'source_is_laravel' => false]);
        $detached->update(['status' => 'active']);
        $settings = app(SettingRepository::class);
        $scope = new SettingScope(SettingScopeType::Gateway);
        $settings->put($scope, 'ai_router.enabled', '1');
        $settings->put($scope, 'ai_router.node_id', (string) $node->id);
        app(CaddySiteCertificates::class)->record($node->id, 'ai-router');
        $settings->put($scope, 'analytics.site.'.$instance->id, json_encode(['domain' => 'shop.fixture.test', 'timezone' => 'Europe/Amsterdam'], JSON_THROW_ON_ERROR));
        $settings->put($scope, 'analytics.site.'.$detached->id, json_encode(['domain' => 'detached.fixture.test', 'timezone' => 'Europe/Amsterdam'], JSON_THROW_ON_ERROR));
        $site = collect(app(DevelopmentSiteRepository::class)->routeSites($route->fresh()))->firstWhere('domain', 'shop.fixture.test');
        requireObservation($site !== null, 'original-route-site');
        file_put_contents("$base/shop-scope", $site->certificateScope ?? $site->scope);
        file_put_contents("$base/tracking-scope", "route-{$tracking->id}-router");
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

    $owner = $argv[3] ?? '';
    requireObservation($mode === 'disable' && in_array($owner, ['stock-php', 'rust'], true), 'owner');
    $instance = Instance::query()->where('name', 'shop')->sole();
    $detached = Instance::query()->where('name', 'detached')->sole();
    $routePath = 'instances/'.$instance->id.'/analytics';
    $detachedPath = 'instances/'.$detached->id.'/analytics';
    $application = 'https://shop.fixture.test/proof.txt';
    $original = tlsRequest($base)->get($application);
    requireObservation($original->ok() && $original->body() === "original fixture route\n", 'original-route-before');
    $dnsBefore = dnsDigests();
    $requests = [];
    $record = static function (string $label, int $before, ?string $requestId = null) use (&$requests): void {
        $row = analyticsActivities()->latest('id')->first();
        requireObservation($row !== null && analyticsActivities()->count() === $before + 1
            && ($requestId === null || $row->request_id === $requestId), 'one-activity-'.$label);
        $requests[$label] = $row->request_id;
    };

    foreach (['10.44.0.3' => 'node_access.required', '10.44.0.5' => 'peer.identity_unknown',
        '10.44.0.6' => 'peer.identity_unknown'] as $peer => $code) {
        $count = analyticsActivities()->count();
        $response = gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $peer]])
            ->withHeader('X-Orbit-Ingress-Peer', $address)->delete('https://gateway.orbit/api/v1/'.$routePath);
        requireObservation($response->status() === 403 && $response->json('error.code') === $code, 'peer-access-refusal');
        $record('peer-'.$peer, $count, $response->header('X-Orbit-Request-Id'));
    }
    $count = analyticsActivities()->count();
    $noAccess = mcpDisable($base, $instance->id, [], '10.44.0.3');
    requireObservation($noAccess->ok() && str_contains($noAccess->body(), 'node_access.required'), 'mcp-node-access-refusal');
    $record('mcp-peer-access', $count);
    foreach (['10.44.0.5', '10.44.0.6'] as $addressWithoutPeer) {
        $count = analyticsActivities()->count();
        $noPeer = mcpDisable($base, $instance->id, [], $addressWithoutPeer);
        requireObservation($noPeer->status() === 403 && str_contains($noPeer->body(), 'peer.identity_unknown')
            && analyticsActivities()->count() === $count, 'mcp-rejects-before-dispatch');
    }

    if ($owner === 'rust') {
        $socket = getenv('ORBIT_RUST_SOCKET');
        requireObservation(is_string($socket) && rename($socket, $socket.'.offline'), 'listener-outage');
        try {
            $count = analyticsActivities()->count();
            $down = gateway($routePath, 'DELETE', [], 'analytics-disable-outage');
            requireObservation($down->status() === 503 && $down->json('error.code') === 'analytics.gateway_unavailable', 'listener-unavailable');
            $record('outage', $count, $down->header('X-Orbit-Request-Id'));
            $count = analyticsActivities()->count();
            $down = mcpDisable($base, $instance->id, ['Idempotency-Key' => 'analytics-disable-outage'], $address);
            requireObservation($down->ok() && str_contains($down->body(), 'analytics.gateway_unavailable'), 'mcp-listener-unavailable');
            $record('mcp-outage', $count);
        } finally {
            requireObservation(rename($socket.'.offline', $socket), 'restore-listener');
        }
    }

    $count = analyticsActivities()->count();
    $invalidKey = gateway($routePath, 'DELETE', ['password' => 'analytics-disable-redaction-marker'], 'bad key!');
    requireObservation($invalidKey->status() === 422 && $invalidKey->json('error.code') === 'validation.failed', 'http-invalid-key');
    $record('http-invalid', $count, $invalidKey->header('X-Orbit-Request-Id'));
    requireObservation(! str_contains((string) analyticsActivities()->latest('id')->value('properties'), 'analytics-disable-redaction-marker'),
        'validation-redacts-activity');
    $count = analyticsActivities()->count();
    $missing = gateway('instances/99999/analytics', 'DELETE', [], 'analytics-missing');
    requireObservation($missing->status() === 404 && $missing->json('error.code') === 'http.404', 'http-missing');
    $record('http-missing', $count, $missing->header('X-Orbit-Request-Id'));
    requireObservation(Operation::query()->where('kind', 'analytics.disable')->count() === 0, 'refusals-admit-nothing');

    // R1 record-only detach (no tracking routes).
    $recordKey = 'analytics-disable-record-only';
    $count = analyticsActivities()->count();
    $r1 = gateway($detachedPath, 'DELETE', [], $recordKey);
    $r1Id = $r1->json('data.id');
    $r1Expected = ['ready' => true, 'enabled' => false, 'detached' => true, 'domain' => 'detached.fixture.test', 'timezone' => 'Europe/Amsterdam'];
    requireObservation($r1->status() === 202 && is_int($r1Id) && $r1->json('data.status') === 'succeeded'
        && $r1->json('data.result') === $r1Expected, 'record-only-admission');
    $record('r1-start', $count, $r1->header('X-Orbit-Request-Id'));
    requireObservation(! DB::table('settings')->where('key', 'analytics.site.'.$detached->id)->exists(), 'record-only-detached');
    $count = analyticsActivities()->count();
    $r1Replay = gateway($detachedPath, 'DELETE', [], $recordKey);
    requireObservation($r1Replay->status() === 202 && $r1Replay->json('data.id') === $r1Id, 'record-only-replay');
    $record('r1-replay', $count, $r1Replay->header('X-Orbit-Request-Id'));

    // Full tracking-route withdrawal.
    $key = 'analytics-disable-private';
    $started = hrtime(true);
    $count = analyticsActivities()->count();
    $first = gateway($routePath, 'DELETE', [], $key);
    $id = $first->json('data.id');
    requireObservation($first->status() === 202 && is_int($id), 'ordinary-admission');
    $record('http-start', $count, $first->header('X-Orbit-Request-Id'));
    file_put_contents("$base/watch-operation", (string) $id);
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === null, 'native-workflow');
    if ($owner === 'rust') {
        $ingress = (string) file_get_contents("$base/rust-listener.log");
        requireObservation(str_contains($ingress, sprintf('family-ingress ["DELETE","/api/v1/%s","%s",202]', $routePath, $address)),
            'rust-listener-admission');
    }
    $deadline = hrtime(true) + 220_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        $app->call([new ReconcileSwampOperations, 'handle']);
        usleep(650_000);
        $operation->refresh();
    }
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'analytics fixture: '.$operation->error_code.PHP_EOL);
    }
    $terminal = gateway('operations/'.$id);
    $expected = ['ready' => true, 'enabled' => false, 'detached' => true, 'domain' => 'shop.fixture.test', 'timezone' => 'Europe/Amsterdam'];
    requireObservation($terminal->ok() && $terminal->json('data.status') === 'succeeded' && $terminal->json('data.result') === $expected, 'ordinary-terminal');

    $count = analyticsActivities()->count();
    $replay = gateway($routePath, 'DELETE', [], $key);
    requireObservation($replay->accepted() && $replay->json('data.id') === $id && Operation::query()->where('kind', 'analytics.disable')->count() === 2, 'same-operation');
    $record('http-replay', $count, $replay->header('X-Orbit-Request-Id'));

    $count = analyticsActivities()->count();
    $mcp = mcpDisable($base, $instance->id, ['Idempotency-Key' => $key], $address);
    requireObservation($mcp->ok(), 'mcp-replay-http');
    $receipt = json_decode((string) $mcp->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR);
    requireObservation(($receipt['operation']['id'] ?? null) === $id && ($receipt['poll']['tool'] ?? null) === 'operation-show'
        && Operation::query()->where('kind', 'analytics.disable')->count() === 2, 'mcp-replay');
    $record('mcp-replay', $count);

    $count = analyticsActivities()->count();
    $search = gatewayClient($base)->post('https://gateway.orbit/mcp/search', [
        'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => ['name' => 'execute_tools', 'arguments' => ['calls' => [
            ['name' => 'instance-analytics-disable', 'arguments' => ['instance' => $instance->id, 'Idempotency-Key' => $key]],
        ]]],
    ]);
    requireObservation($search->ok() && Operation::query()->where('kind', 'analytics.disable')->count() === 2, 'mcp-search-replay');
    $record('mcp-search-replay', $count);

    if ($owner === 'rust') {
        $count = analyticsActivities()->count();
        $traceBefore = (string) file_get_contents("$base/rust-listener.log");
        touch("$base/switchback.request");
        $switchDeadline = microtime(true) + 35;
        while (! is_file("$base/switched-back") && microtime(true) < $switchDeadline) {
            usleep(100_000);
        }
        requireObservation(is_file("$base/switched-back"), 'gateway-reloaded-with-php-admission');
        $switchback = gateway($routePath, 'DELETE', [], $key);
        requireObservation($switchback->status() === 202 && $switchback->json('data.id') === $id
            && Operation::query()->where('kind', 'analytics.disable')->count() === 2, 'php-switchback');
        $record('switchback', $count, $switchback->header('X-Orbit-Request-Id'));
        requireObservation($traceBefore === (string) file_get_contents("$base/rust-listener.log")
            && file_exists((string) getenv('ORBIT_RUST_SOCKET')), 'php-switchback-bypasses-running-listener');
    }

    $dns = [$dnsBefore, dnsDigests()];
    if ($owner === 'rust') {
        $log = (string) file_get_contents("$base/rust.log");
        requireObservation(preg_match('/^analytics-dns-parity (\[[^\r\n]+\])$/m', $log, $match) === 1
            && json_decode($match[1], true, flags: JSON_THROW_ON_ERROR) === $dns, 'live-dns-byte-parity');
    }
    $reverb = observeEvents($base, $id, $r1Id, $requests);
    requireObservation(! Route::query()->where('domain', 'analytics.shop.fixture.test')->exists(), 'tracking-route-deleted');
    requireObservation(! DB::table('settings')->where('key', 'analytics.site.'.$instance->id)->exists(), 'site-setting-deleted');
    requireObservation(tlsRequest($base)->get($application)->body() === $original->body(), 'original-route-after');
    requireObservation(! str_contains((string) file_get_contents("$base/reverb-events.jsonl"), 'analytics-disable-redaction-marker'), 'public-redaction');

    echo json_encode(['owner' => $owner, 'status' => 'succeeded', 'http_status' => 202, 'result' => $expected,
        'record_only_result' => $r1Expected, 'run_id' => $operation->state['swamp_run_id'],
        'same_receipt' => true, 'original_route_unchanged' => true, 'public_outputs_redacted' => true,
        'dns' => $dns, 'reverb' => $reverb,
        'engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6)], JSON_THROW_ON_ERROR);
} catch (Throwable $failure) {
    fwrite(STDERR, 'analytics fixture: exception-'.basename($failure->getFile()).'-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
