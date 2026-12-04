<?php

declare(strict_types=1);

use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Query\Builder;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

function requireObservation(bool $matches, string $check): void
{
    if (! $matches) {
        fwrite(STDERR, "metrics fixture: {$check}\n");
        exit(1);
    }
}

function gatewayClient(string $base): PendingRequest
{
    return Http::acceptJson()->withoutRedirecting()->timeout(8)
        ->withOptions(['verify' => "$base/orbit/ca/root.pem", 'proxy' => '']);
}

function gateway(string $base, string $path, string $method = 'GET', ?array $input = null, ?string $key = null): Response
{
    $request = gatewayClient($base);
    if ($key !== null) {
        $request = $request->withHeader('Idempotency-Key', $key);
    }
    if ($input !== null && $input !== []) {
        $request = $request->withBody(json_encode((object) $input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://gateway.orbit/api/v1/'.$path);
}

function mcpDisableExporter(string $base, array $arguments, string $address): Response
{
    return gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $address]])
        ->post('https://gateway.orbit/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
            'params' => ['name' => 'metrics-exporter-disable', 'arguments' => $arguments]]);
}

function exporterActivities(): Builder
{
    return DB::table('activity_log')->where('command', 'metrics:exporter:disable');
}

function observeEvents(string $base, int $operation, array $requests, string $owner): array
{
    $deadline = microtime(true) + 12;
    $read = static function () use ($base): array {
        return array_values(array_filter(array_map(static fn (string $line): mixed => json_decode($line, true),
            @file("$base/reverb-events.jsonl", FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) ?: []), is_array(...)));
    };
    do {
        $frames = $read();
        $terminal = array_filter($frames, static fn (array $frame): bool => $frame['channel'] === 'private-orbit'
            && str_starts_with($frame['event'], 'operation.')
            && ($frame['payload']['data']['id'] ?? null) === $operation
            && ($frame['payload']['data']['status'] ?? null) === 'succeeded');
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
            requireObservation($data['kind'] === 'metrics.exporter_disable', 'reverb-operation-kind');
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
    $expected = $owner === 'stock-php' ? ['queued', 'running', 'succeeded'] : ['queued', 'succeeded'];
    requireObservation(($lifecycle["private-orbit:$operation"] ?? []) === $expected, 'reverb-operation-terminal');
    foreach ($requests as $label => $_) {
        requireObservation(array_column($activities[$label] ?? [], 0) === ['activity.created', 'activity.updated'],
            'reverb-activity-'.$label);
    }

    return [
        'operation' => $lifecycle["private-orbit:$operation"],
        'activity' => $activities,
    ];
}

try {
    [$script, $mode, $base] = $argv;
    $address = getenv('GATEWAY_ADDRESS');
    requireObservation(preg_match('#\A/home/orbit/metrics-expdis-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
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
        $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '=');
        $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
        ]));
        foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
            $gateway->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $target = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'target', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2',
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
        ]));
        app(ExporterPreferenceRepository::class)->put($target->id, ExporterPreference::Enabled);
        Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'peer-3', 'wireguard_ip' => '10.44.0.3', 'public_ssh_host' => '10.44.0.3',
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
        ]));
        Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'peer-5', 'wireguard_ip' => '10.44.0.5', 'public_ssh_host' => '10.44.0.5',
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'failed', 'user' => 'orbit',
        ]));
        Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'macos-node', 'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7',
            'platform' => 'macos', 'architecture' => 'arm64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
        ]));
        $rendered = app(NodeCaddyfileRenderer::class)->render($gateway);
        requireObservation($gateway->id === 1 && $target->id === 2 && $rendered->buildable(), 'base-caddy');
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
        $swampAddr = config('swamp.address');
        $ca = config('swamp.ca_path');
        $token = config('swamp.run_token');
        requireObservation(is_string($swampAddr) && $swampAddr !== '' && is_string($ca) && is_readable($ca)
            && is_string($token) && $token !== '', 'swamp-connection-input');
        try {
            $client->connect(new WebSocketEndpoint($swampAddr, 443, 'swamp.orbit', '/', $ca, $token), 5);
        } catch (Throwable $failure) {
            $code = $failure->getCode();
            requireObservation(false, 'swamp-websocket-'.(is_int($code) ? $code : 0));
        } finally {
            $client->close();
        }
        exit;
    }

    $owner = $argv[3] ?? '';
    requireObservation($mode === 'disable' && in_array($owner, ['stock-php', 'rust'], true), 'disable-mode');
    $preferences = app(ExporterPreferenceRepository::class);
    requireObservation($preferences->get(2) === ExporterPreference::Enabled, 'initial-preference');

    $requests = [];
    $record = static function (string $label, int $before, ?string $requestId = null) use (&$requests): void {
        $row = exporterActivities()->latest('id')->first();
        requireObservation($row !== null && exporterActivities()->count() === $before + 1
            && ($requestId === null || $row->request_id === $requestId), 'one-activity-'.$label);
        $requests[$label] = $row->request_id;
    };

    // 1. Peer and node-access refusals over HTTP and MCP.
    foreach (['10.44.0.3' => 'node_access.required', '10.44.0.5' => 'peer.identity_unknown',
        '10.44.0.6' => 'peer.identity_unknown'] as $peer => $code) {
        $count = exporterActivities()->count();
        $response = gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $peer]])
            ->withHeader('X-Orbit-Ingress-Peer', $address)
            ->delete('https://gateway.orbit/api/v1/metrics/exporters/2');
        requireObservation($response->status() === 403 && $response->json('error.code') === $code, 'peer-refusal-'.$peer);
        $record('peer-'.$peer, $count, $response->header('X-Orbit-Request-Id'));
    }
    $count = exporterActivities()->count();
    $noAccess = mcpDisableExporter($base, ['node' => 2], '10.44.0.3');
    requireObservation($noAccess->ok() && str_contains($noAccess->body(), 'node_access.required'), 'mcp-node-access-refusal');
    $record('mcp-peer-access', $count);
    foreach (['10.44.0.5', '10.44.0.6'] as $addressWithoutPeer) {
        $count = exporterActivities()->count();
        $noPeer = mcpDisableExporter($base, ['node' => 2], $addressWithoutPeer);
        requireObservation($noPeer->status() === 403 && str_contains($noPeer->body(), 'peer.identity_unknown')
            && exporterActivities()->count() === $count, 'mcp-rejects-before-dispatch');
    }

    // 2. Listener outage check (Rust leg only): 503 + 1 Activity each over HTTP and MCP.
    if ($owner === 'rust') {
        $socket = getenv('ORBIT_RUST_SOCKET');
        requireObservation(is_string($socket) && rename($socket, $socket.'.offline'), 'listener-outage');
        try {
            $count = exporterActivities()->count();
            $down = gateway($base, 'metrics/exporters/2', 'DELETE', null, 'metrics-exporter-disable-outage');
            requireObservation($down->status() === 503 && $down->json('error.code') === 'metrics.gateway_unavailable', 'listener-unavailable');
            $record('outage', $count, $down->header('X-Orbit-Request-Id'));
            $count = exporterActivities()->count();
            $downMcp = mcpDisableExporter($base, ['node' => 2, 'Idempotency-Key' => 'metrics-exporter-disable-outage'], $address);
            requireObservation($downMcp->ok() && str_contains($downMcp->body(), 'metrics.gateway_unavailable'), 'mcp-listener-unavailable');
            $record('mcp-outage', $count);
        } finally {
            requireObservation(rename($socket.'.offline', $socket), 'restore-listener');
        }
    }

    // 3. Binding, eligibility, validation, and redaction checks.
    $count = exporterActivities()->count();
    $missing = gateway($base, 'metrics/exporters/999', 'DELETE');
    requireObservation($missing->status() === 404 && $missing->json('error.code') === 'http.404', 'http-missing-node');
    $record('http-missing-node', $count, $missing->header('X-Orbit-Request-Id'));

    $count = exporterActivities()->count();
    $inactive = gateway($base, 'metrics/exporters/4', 'DELETE', ['password' => 'metrics-exporter-disable-redaction-marker']);
    requireObservation($inactive->status() === 409 && $inactive->json('error.code') === 'metrics.exporter_node_inactive', 'http-inactive-node');
    $record('http-inactive-node', $count, $inactive->header('X-Orbit-Request-Id'));
    requireObservation(! str_contains((string) exporterActivities()->latest('id')->value('properties'), 'metrics-exporter-disable-redaction-marker'),
        'activity-redacts-secret');

    $count = exporterActivities()->count();
    $platform = gateway($base, 'metrics/exporters/5', 'DELETE');
    requireObservation($platform->status() === 422 && $platform->json('error.code') === 'metrics.platform_unsupported', 'http-unsupported-platform');
    $record('http-unsupported-platform', $count, $platform->header('X-Orbit-Request-Id'));

    $count = exporterActivities()->count();
    $ineligible = gateway($base, 'metrics/exporters/3', 'DELETE');
    requireObservation($ineligible->status() === 409 && $ineligible->json('error.code') === 'metrics.exporter_node_ineligible', 'http-ineligible-node');
    $record('http-ineligible-node', $count, $ineligible->header('X-Orbit-Request-Id'));

    $count = exporterActivities()->count();
    $badKey = gateway($base, 'metrics/exporters/2', 'DELETE', null, 'invalid key with spaces');
    requireObservation($badKey->status() === 422 && $badKey->json('error.code') === 'validation.failed', 'http-invalid-key');
    $record('http-invalid-key', $count, $badKey->header('X-Orbit-Request-Id'));
    requireObservation(Operation::query()->where('kind', 'metrics.exporter_disable')->count() === 0, 'refusals-admit-nothing');

    // 4. Real exporter disable over HTTP.
    $key = 'metrics-exporter-disable-proof-http';
    $started = hrtime(true);
    $count = exporterActivities()->count();
    $first = gateway($base, 'metrics/exporters/2', 'DELETE', null, $key);
    $id = $first->json('data.id');
    requireObservation($first->status() === 202 && is_int($id), 'ordinary-admission');
    $record('http-start', $count, $first->header('X-Orbit-Request-Id'));
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), 'worker-owner');
    if ($owner === 'rust') {
        $ingress = (string) file_get_contents("$base/rust-listener.log");
        requireObservation(str_contains($ingress, sprintf('family-ingress ["DELETE","/api/v1/metrics/exporters/2","%s",202]', $address)),
            'rust-listener-admission');
    }
    $deadline = hrtime(true) + 60_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(200_000);
        $operation->refresh();
    }
    $terminal = gateway($base, 'operations/'.$id);
    requireObservation($terminal->status() === 200 && $terminal->json('data.status') === 'succeeded', 'ordinary-terminal');
    requireObservation($preferences->get(2) === ExporterPreference::Disabled, 'preference-updated');

    // 5. Replay over HTTP, MCP, and /mcp/search, plus idempotency conflict and Metrics-owner refusal.
    $count = exporterActivities()->count();
    $replay = gateway($base, 'metrics/exporters/2', 'DELETE', null, $key);
    requireObservation($replay->status() === 202 && $replay->json('data.id') === $id
        && Operation::query()->where('kind', 'metrics.exporter_disable')->count() === 1, 'http-replay');
    $record('http-replay', $count, $replay->header('X-Orbit-Request-Id'));

    $count = exporterActivities()->count();
    $mcp = mcpDisableExporter($base, ['node' => 2, 'Idempotency-Key' => $key], $address);
    requireObservation($mcp->ok(), 'mcp-replay-http');
    $receipt = json_decode((string) $mcp->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR);
    requireObservation(($receipt['operation']['id'] ?? null) === $id && ($receipt['poll']['tool'] ?? null) === 'operation-show'
        && Operation::query()->where('kind', 'metrics.exporter_disable')->count() === 1, 'mcp-replay');
    $record('mcp-replay', $count);

    $count = exporterActivities()->count();
    $search = gatewayClient($base)->post('https://gateway.orbit/mcp/search', [
        'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => ['name' => 'execute_tools', 'arguments' => ['calls' => [
            ['name' => 'metrics-exporter-disable', 'arguments' => ['node' => 2, 'Idempotency-Key' => $key]],
        ]]],
    ]);
    requireObservation($search->ok() && Operation::query()->where('kind', 'metrics.exporter_disable')->count() === 1, 'mcp-search-replay');
    $record('mcp-search-replay', $count);

    $count = exporterActivities()->count();
    $conflict = gateway($base, 'metrics/exporters/1', 'DELETE', null, $key);
    requireObservation($conflict->status() === 409 && $conflict->json('error.code') === 'operation.idempotency_conflict', 'http-conflict');
    $record('http-conflict', $count, $conflict->header('X-Orbit-Request-Id'));

    Node::query()->findOrFail(1)->roles()->create(['role' => RoleName::Metrics, 'status' => 'active']);
    $count = exporterActivities()->count();
    $ownerDenied = gateway($base, 'metrics/exporters/1', 'DELETE', null, 'metrics-exporter-disable-owner');
    requireObservation($ownerDenied->status() === 422 && $ownerDenied->json('error.code') === 'node.role_conflict', 'http-metrics-owner');
    $record('http-metrics-owner', $count, $ownerDenied->header('X-Orbit-Request-Id'));

    // 6. Switch back to PHP-FPM (Rust leg only) and replay.
    if ($owner === 'rust') {
        $count = exporterActivities()->count();
        $traceBefore = (string) file_get_contents("$base/rust-listener.log");
        touch("$base/switchback.request");
        chmod("$base/switchback.request", 0644);
        $switchDeadline = microtime(true) + 35;
        while (! is_file("$base/switched-back") && microtime(true) < $switchDeadline) {
            usleep(100_000);
        }
        requireObservation(is_file("$base/switched-back"), 'gateway-reloaded-with-php-admission');
        $switchback = gateway($base, 'metrics/exporters/2', 'DELETE', null, $key);
        requireObservation($switchback->status() === 202 && $switchback->json('data.id') === $id
            && Operation::query()->where('kind', 'metrics.exporter_disable')->count() === 1, 'php-switchback');
        $record('switchback', $count, $switchback->header('X-Orbit-Request-Id'));
        requireObservation($traceBefore === (string) file_get_contents("$base/rust-listener.log")
            && file_exists((string) getenv('ORBIT_RUST_SOCKET')), 'php-switchback-bypasses-running-listener');
    }

    $reverb = observeEvents($base, $id, $requests, $owner);
    requireObservation(! str_contains((string) file_get_contents("$base/reverb-events.jsonl"), 'metrics-exporter-disable-redaction-marker'), 'public-redaction');

    echo json_encode([
        'owner' => $owner,
        'http_status' => 202,
        'status' => 'succeeded',
        'result' => $terminal->json('data.result'),
        'preference' => $preferences->get(2)?->value,
        'run_id' => $operation->state['swamp_run_id'] ?? null,
        'host_engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'same_receipt' => true,
        'public_outputs_redacted' => true,
        'reverb' => $reverb,
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6),
    ], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (Throwable $failure) {
    fwrite(STDERR, 'metrics fixture: exception-'.basename($failure->getFile()).'-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
