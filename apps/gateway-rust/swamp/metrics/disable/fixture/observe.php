<?php

declare(strict_types=1);

use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Caddy\Build\CaddySiteCertificates;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Query\Builder;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;

const VOLUMES = ['orbit-metrics-prometheus-data', 'orbit-metrics-grafana-data'];
const CONTAINERS = ['orbit-metrics-prometheus', 'orbit-metrics-grafana'];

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
    if ($input !== null) {
        $request = $request->withBody(json_encode((object) $input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://gateway.orbit/api/v1/'.$path);
}

function mcpDisable(string $base, array $arguments, string $address): Response
{
    return gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $address]])
        ->post('https://gateway.orbit/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
            'params' => ['name' => 'metrics-disable', 'arguments' => $arguments]]);
}

function disableActivities(): Builder
{
    return DB::table('activity_log')->where('command', 'metrics:disable');
}

function ownedVolumes(string $base): array
{
    $paths = [];
    foreach (VOLUMES as $name) {
        $inspect = Process::timeout(5)->run(['docker', 'volume', 'inspect', '--format', '{{.Mountpoint}}', $name]);
        $path = trim($inspect->output());
        requireObservation($inspect->successful() && $path === "$base/docker-data/volumes/$name/_data", 'owned-volume-mount');
        $labels = Process::timeout(5)->run(['docker', 'volume', 'inspect', '--format', '{{json .Labels}}', $name]);
        $decoded = json_decode($labels->output(), true);
        $service = substr($name, strlen('orbit-metrics-'), -strlen('-data'));
        requireObservation($labels->successful() && ($decoded['com.orbit.managed'] ?? null) === 'metrics'
            && ($decoded['com.orbit.metrics.volume'] ?? null) === $service, 'owned-volume-labels');
        $paths[$name] = $path;
    }

    return $paths;
}

function caddyServesMetrics(): bool
{
    $adapt = Process::timeout(5)->run(['/usr/bin/caddy', 'adapt', '--config', '/etc/caddy/Caddyfile', '--adapter', 'caddyfile']);
    requireObservation($adapt->successful(), 'caddy-adapt');
    $document = json_decode($adapt->output(), true, flags: JSON_THROW_ON_ERROR);
    $hostMatchers = data_get($document, 'apps.http.servers.*.routes.*.match.*.host', []);
    foreach ($hostMatchers as $hosts) {
        if (is_array($hosts) && in_array('metrics.orbit', $hosts, true)) {
            return true;
        }
    }

    return false;
}

function observeEvents(string $base, int $operation, array $requests): array
{
    $deadline = microtime(true) + 12;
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
            requireObservation($data['kind'] === 'metrics.disable', 'reverb-operation-kind');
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
    requireObservation(preg_match('#\A/home/orbit/metrics-disable-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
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
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '='),
        ]));
        foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
            $node->roles()->create(['role' => $role, 'status' => 'active']);
        }
        foreach (['10.44.0.3' => 'active', '10.44.0.5' => 'failed'] as $peer => $status) {
            Node::withoutEvents(fn (): Node => Node::query()->create([
                'name' => 'peer-'.substr($peer, -1), 'wireguard_ip' => $peer, 'public_ssh_host' => $peer,
                'platform' => 'linux', 'architecture' => 'x86_64', 'status' => $status, 'user' => 'orbit',
            ]));
        }
        $settings = app(SettingRepository::class);
        $scope = new SettingScope(SettingScopeType::Gateway);
        $settings->put($scope, 'ai_router.enabled', '1');
        $settings->put($scope, 'ai_router.node_id', (string) $node->id);
        app(CaddySiteCertificates::class)->record($node->id, 'ai-router');
        $rendered = app(NodeCaddyfileRenderer::class)->render($node);
        requireObservation($node->id === 1 && $rendered->buildable(), 'base-caddy');
        echo $rendered->content;
        exit;
    }
    if ($mode === 'executor-keys') {
        $signing = sodium_crypto_sign_keypair();
        $recipient = sodium_crypto_box_keypair();
        $seed = NatsCredentials::newSeed();
        file_put_contents("$base/keys/account", $seed);
        file_put_contents("$base/keys/gateway", NatsCredentials::userSeed($seed, 'gateway'));
        file_put_contents("$base/keys/signing", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/public", base64_encode(sodium_crypto_sign_publickey($signing)));
        file_put_contents("$base/keys/recipient.key", sodium_crypto_box_secretkey($recipient));
        file_put_contents("$base/keys/recipients.json", json_encode([1 => base64_encode(sodium_crypto_box_publickey($recipient))], JSON_THROW_ON_ERROR));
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
    if ($mode === 'executor-ready') {
        $bus = app(EngineBus::class);
        $bus->ensureNode(1);
        $deadline = hrtime(true) + 15_000_000_000;
        do {
            if ($bus->supportsNodePlan(1, ['docker.promtool.validate', 'docker.volume.read', 'file.sealed.ensure', 'tls.ensure_csr', 'ufw.ensure_rule'], ['file.sealed.ensure_numeric_owner', 'ufw.ensure_rule_untagged_input'])) {
                exit;
            }
            usleep(200_000);
        } while (hrtime(true) < $deadline);
        requireObservation(false, 'executor-capabilities');
    }

    $owner = $argv[3] ?? '';
    requireObservation($mode === 'disable' && in_array($owner, ['stock-php', 'rust'], true), 'disable-mode');
    $node = Node::query()->where('wireguard_ip', $address)->sole();
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Node, $node->id);
    $passwordKey = NativeMetricsCredentialManager::ActivePasswordKey;
    $baselineCaddy = file_get_contents('/etc/caddy/Caddyfile');
    requireObservation(is_string($baselineCaddy) && ! caddyServesMetrics(), 'caddy-baseline');
    file_put_contents('/etc/orbit/metrics-fixture-unrelated', 'unrelated sentinel');

    // 0. Enable Metrics first so disable exercises a real live stack.
    $enableResponse = gateway($base, 'metrics', 'POST', ['node_id' => $node->id], 'metrics-disable-setup-enable');
    $enableId = $enableResponse->json('data.id');
    requireObservation($enableResponse->status() === 202 && is_int($enableId), 'setup-enable-admission');
    $enableOp = Operation::query()->findOrFail($enableId);
    $enableDeadline = hrtime(true) + 185_000_000_000;
    while (! $enableOp->status->terminal() && hrtime(true) < $enableDeadline) {
        if ($owner === 'stock-php') {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(650_000);
        $enableOp->refresh();
    }
    requireObservation($enableOp->status->value === 'succeeded', 'setup-enable-terminal');
    requireObservation(caddyServesMetrics(), 'setup-enable-caddy');
    $password = $settings->get($scope, $passwordKey);
    requireObservation(is_string($password) && $password !== '', 'setup-protected-credential');
    $paths = ownedVolumes($base);
    foreach ($paths as $path) {
        file_put_contents("$path/metrics-fixture-sentinel", 'retained proof data');
    }

    $requests = [];
    $record = static function (string $label, int $before, ?string $requestId = null) use (&$requests): void {
        $row = disableActivities()->latest('id')->first();
        requireObservation($row !== null && disableActivities()->count() === $before + 1
            && ($requestId === null || $row->request_id === $requestId), 'one-activity-'.$label);
        $requests[$label] = $row->request_id;
    };

    // 1. Peer and node-access refusals over HTTP and MCP.
    foreach (['10.44.0.3' => 'node_access.required', '10.44.0.5' => 'peer.identity_unknown',
        '10.44.0.6' => 'peer.identity_unknown'] as $peer => $code) {
        $count = disableActivities()->count();
        $response = gatewayClient($base)->withOptions(['curl' => [CURLOPT_INTERFACE => $peer]])
            ->withHeader('X-Orbit-Ingress-Peer', $address)
            ->delete('https://gateway.orbit/api/v1/metrics', ['force' => true]);
        requireObservation($response->status() === 403 && $response->json('error.code') === $code, 'peer-refusal-'.$peer);
        $record('peer-'.$peer, $count, $response->header('X-Orbit-Request-Id'));
    }
    $count = disableActivities()->count();
    $noAccess = mcpDisable($base, ['force' => true], '10.44.0.3');
    requireObservation($noAccess->ok() && str_contains($noAccess->body(), 'node_access.required'), 'mcp-node-access-refusal');
    $record('mcp-peer-access', $count);
    foreach (['10.44.0.5', '10.44.0.6'] as $addressWithoutPeer) {
        $count = disableActivities()->count();
        $noPeer = mcpDisable($base, ['force' => true], $addressWithoutPeer);
        requireObservation($noPeer->status() === 403 && str_contains($noPeer->body(), 'peer.identity_unknown')
            && disableActivities()->count() === $count, 'mcp-rejects-before-dispatch');
    }

    // 2. Listener outage check (Rust leg only): 503 + 1 Activity each over HTTP and MCP.
    if ($owner === 'rust') {
        $socket = getenv('ORBIT_RUST_SOCKET');
        requireObservation(is_string($socket) && rename($socket, $socket.'.offline'), 'listener-outage');
        try {
            $count = disableActivities()->count();
            $down = gateway($base, 'metrics', 'DELETE', ['force' => true], 'metrics-disable-outage');
            requireObservation($down->status() === 503 && $down->json('error.code') === 'metrics.gateway_unavailable', 'listener-unavailable');
            $record('outage', $count, $down->header('X-Orbit-Request-Id'));
            $count = disableActivities()->count();
            $downMcp = mcpDisable($base, ['force' => true, 'Idempotency-Key' => 'metrics-disable-outage'], $address);
            requireObservation($downMcp->ok() && str_contains($downMcp->body(), 'metrics.gateway_unavailable'), 'mcp-listener-unavailable');
            $record('mcp-outage', $count);
        } finally {
            requireObservation(rename($socket.'.offline', $socket), 'restore-listener');
        }
    }

    // 3. Validation, redaction, and force_required checks.
    $count = disableActivities()->count();
    $badForce = gateway($base, 'metrics', 'DELETE', ['force' => 'yes']);
    requireObservation($badForce->status() === 422 && $badForce->json('error.code') === 'validation.failed'
        && $badForce->json('error.details.force') === ['The force field must be true or false.'], 'http-invalid-force');
    $record('http-invalid-force', $count, $badForce->header('X-Orbit-Request-Id'));

    $count = disableActivities()->count();
    $purgeNoForce = gateway($base, 'metrics', 'DELETE', ['purge_data' => true]);
    requireObservation($purgeNoForce->status() === 422 && $purgeNoForce->json('error.code') === 'validation.failed'
        && $purgeNoForce->json('error.details.force') === ['The force field must be true when purge data is requested.'], 'http-purge-without-force');
    $record('http-purge-without-force', $count, $purgeNoForce->header('X-Orbit-Request-Id'));

    $count = disableActivities()->count();
    $badBody = gateway($base, 'metrics', 'DELETE', ['force' => true, 'password' => 'metrics-disable-redaction-marker']);
    requireObservation($badBody->status() === 422 && $badBody->json('error.code') === 'validation.failed'
        && $badBody->json('error.details.body') === ['The request body contains unsupported top-level keys.'], 'http-invalid-body');
    $record('http-invalid-body', $count, $badBody->header('X-Orbit-Request-Id'));
    requireObservation(! str_contains((string) disableActivities()->latest('id')->value('properties'), 'metrics-disable-redaction-marker'),
        'validation-redacts-activity');

    $count = disableActivities()->count();
    $forceRequired = gateway($base, 'metrics', 'DELETE', ['force' => false]);
    requireObservation($forceRequired->status() === 422 && $forceRequired->json('error.code') === 'metrics.force_required', 'http-force-required');
    $record('http-force-required', $count, $forceRequired->header('X-Orbit-Request-Id'));
    requireObservation(Operation::query()->where('kind', 'metrics.disable')->count() === 0, 'refusals-admit-nothing');

    // 4. Real Metrics disable over HTTP.
    $key = 'metrics-disable-proof-http';
    $started = hrtime(true);
    $count = disableActivities()->count();
    $first = gateway($base, 'metrics', 'DELETE', ['force' => true, 'purge_data' => false], $key);
    $id = $first->json('data.id');
    if ($first->status() !== 202) {
        $code = $first->json('error.code');
        if (is_string($code) && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $code)) {
            fwrite(STDERR, 'metrics fixture: admission-'.$code.PHP_EOL);
        }
    }
    requireObservation($first->status() === 202 && is_int($id), 'ordinary-admission');
    $record('http-start', $count, $first->header('X-Orbit-Request-Id'));
    file_put_contents("$base/watch-operation", (string) $id);
    chmod("$base/watch-operation", 0644);
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), 'worker-owner');
    if ($owner === 'rust') {
        $ingress = (string) file_get_contents("$base/rust-listener.log");
        requireObservation(str_contains($ingress, sprintf('family-ingress ["DELETE","/api/v1/metrics","%s",202]', $address)),
            'rust-listener-admission');
    }
    $deadline = hrtime(true) + 185_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(650_000);
        $operation->refresh();
    }
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'metrics fixture: '.$operation->error_code.PHP_EOL);
        if ($owner === 'rust') {
            $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->get(['name', 'action', 'status', 'error_code']);
            fwrite(STDERR, 'metrics receipt count: '.$steps->count().PHP_EOL);
            foreach ($steps as $step) {
                if ($step->status === 'failed' && preg_match('/\A[a-z0-9._-]{1,100}\z/D', $step->name)
                    && preg_match('/\A[a-z0-9._-]{1,64}\z/D', $step->action)
                    && preg_match('/\A[a-z0-9._-]{1,128}\z/D', $step->error_code ?? '')) {
                    fwrite(STDERR, "metrics receipt: {$step->name} {$step->action} {$step->error_code}\n");
                }
            }
        }
    }
    $terminal = gateway($base, 'operations/'.$id);
    requireObservation($terminal->status() === 200 && $terminal->json('data.status') === 'succeeded', 'ordinary-terminal');
    $fencesReleased = $operation->lock_key === null
        && ! Operation::query()->where('lock_key', MetricsMutationFence::LockKey)->exists()
        && ! DB::table('route_publication_holds')->where('operation_id', $id)->exists();
    requireObservation($fencesReleased, 'fences-released');

    // 5. Verify live Metrics host cleanup after disable.
    $paths = ownedVolumes($base);
    $retained = count(array_filter($paths, static fn (string $path): bool => is_file("$path/metrics-fixture-sentinel")
        && file_get_contents("$path/metrics-fixture-sentinel") === 'retained proof data'));
    $remaining = 0;
    foreach (CONTAINERS as $name) {
        if (Process::timeout(5)->run(['docker', 'container', 'inspect', '--format', '{{.Id}}', $name])->successful()) {
            $remaining++;
        }
    }
    $caddy = file_get_contents('/etc/caddy/Caddyfile');
    $tls = Process::timeout(7)->run(['/usr/bin/curl', '--noproxy', '*', '--silent', '--output', '/dev/null',
        '--connect-timeout', '3', '--max-time', '5', '--cacert', "$base/orbit/ca/root.pem",
        '--resolve', "metrics.orbit:443:$address", 'https://metrics.orbit/']);
    $gatewayStillServed = Http::withoutRedirecting()->withOptions(['proxy' => '', 'verify' => "$base/orbit/ca/root.pem"])
        ->timeout(5)->get('https://gateway.orbit/up');
    $rules = Process::timeout(5)->run(['/usr/sbin/ufw', 'status']);
    $exporter = Process::timeout(5)->run(['/usr/bin/dpkg-query', '-W', '-f', '${db:Status-Abbrev}', 'prometheus-node-exporter']);
    $host = [
        'owned_containers' => $remaining,
        'owned_volumes' => count($paths),
        'retained_sentinels' => $retained,
        'protected_credential_retained' => $settings->get($scope, $passwordKey) === $password,
        'configuration_absent' => ! file_exists('/etc/orbit/metrics'),
        'metrics_certificate_absent' => ! file_exists('/etc/caddy/orbit-metrics-cert-current'),
        'site_withdrawn' => ! caddyServesMetrics(),
        'metrics_tls_withdrawn' => in_array($tls->exitCode(), [35, 60], true),
        'caddy_restored' => $caddy === $baselineCaddy,
        'gateway_still_served' => $gatewayStillServed->status() === 200,
        'unrelated_retained' => file_get_contents('/etc/orbit/metrics-fixture-unrelated') === 'unrelated sentinel',
        'firewall_cleared' => $rules->successful() && ! preg_match('/\b(?:3000|9100|9102|9103|9114)\/tcp\b/', $rules->output()),
        'exporter_removed' => ! str_starts_with($exporter->output(), 'ii')
            && ! file_exists('/usr/local/bin/orbit-cadvisor')
            && ! file_exists('/etc/systemd/system/orbit-cadvisor.service')
            && ! file_exists('/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf'),
        'exporter_directories_retained' => is_dir('/etc/systemd/system/prometheus-node-exporter.service.d')
            && is_dir('/etc/orbit/service-metrics'),
    ];

    // 6. Replay over HTTP, MCP, and /mcp/search, plus key conflict and not-assigned conflict.
    $count = disableActivities()->count();
    $replay = gateway($base, 'metrics', 'DELETE', ['force' => true, 'purge_data' => false], $key);
    requireObservation($replay->status() === 202 && $replay->json('data.id') === $id
        && Operation::query()->where('kind', 'metrics.disable')->count() === 1, 'http-replay');
    $record('http-replay', $count, $replay->header('X-Orbit-Request-Id'));

    $count = disableActivities()->count();
    $mcp = mcpDisable($base, ['force' => true, 'purge_data' => false, 'Idempotency-Key' => $key], $address);
    requireObservation($mcp->ok(), 'mcp-replay-http');
    $receipt = json_decode((string) $mcp->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR);
    requireObservation(($receipt['operation']['id'] ?? null) === $id && ($receipt['poll']['tool'] ?? null) === 'operation-show'
        && Operation::query()->where('kind', 'metrics.disable')->count() === 1, 'mcp-replay');
    $record('mcp-replay', $count);

    $count = disableActivities()->count();
    $search = gatewayClient($base)->post('https://gateway.orbit/mcp/search', [
        'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => ['name' => 'execute_tools', 'arguments' => ['calls' => [
            ['name' => 'metrics-disable', 'arguments' => ['force' => true, 'purge_data' => false, 'Idempotency-Key' => $key]],
        ]]],
    ]);
    requireObservation($search->ok() && Operation::query()->where('kind', 'metrics.disable')->count() === 1, 'mcp-search-replay');
    $record('mcp-search-replay', $count);

    $count = disableActivities()->count();
    $conflict = gateway($base, 'metrics', 'DELETE', ['force' => true, 'purge_data' => true], $key);
    requireObservation($conflict->status() === 409 && $conflict->json('error.code') === 'operation.idempotency_conflict', 'http-conflict');
    $record('http-conflict', $count, $conflict->header('X-Orbit-Request-Id'));

    $count = disableActivities()->count();
    $notAssigned = gateway($base, 'metrics', 'DELETE', ['force' => true], 'metrics-disable-not-assigned');
    requireObservation($notAssigned->status() === 422 && $notAssigned->json('error.code') === 'node.role_conflict', 'http-not-assigned');
    $record('http-not-assigned', $count, $notAssigned->header('X-Orbit-Request-Id'));

    // 7. Switch back to PHP-FPM (Rust leg only) and replay.
    if ($owner === 'rust') {
        $count = disableActivities()->count();
        $traceBefore = (string) file_get_contents("$base/rust-listener.log");
        touch("$base/switchback.request");
        chmod("$base/switchback.request", 0644);
        $switchDeadline = microtime(true) + 35;
        while (! is_file("$base/switched-back") && microtime(true) < $switchDeadline) {
            usleep(100_000);
        }
        requireObservation(is_file("$base/switched-back"), 'gateway-reloaded-with-php-admission');
        $switchback = gateway($base, 'metrics', 'DELETE', ['force' => true, 'purge_data' => false], $key);
        requireObservation($switchback->status() === 202 && $switchback->json('data.id') === $id
            && Operation::query()->where('kind', 'metrics.disable')->count() === 1, 'php-switchback');
        $record('switchback', $count, $switchback->header('X-Orbit-Request-Id'));
        requireObservation($traceBefore === (string) file_get_contents("$base/rust-listener.log")
            && file_exists((string) getenv('ORBIT_RUST_SOCKET')), 'php-switchback-bypasses-running-listener');
    }

    $reverb = observeEvents($base, $id, $requests);
    requireObservation(! str_contains((string) file_get_contents("$base/reverb-events.jsonl"), 'metrics-disable-redaction-marker'), 'public-redaction');

    echo json_encode([
        'owner' => $owner,
        'http_status' => 202,
        'status' => 'succeeded',
        'result' => $terminal->json('data.result'),
        'run_id' => $operation->state['swamp_run_id'] ?? null,
        'host_engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'same_receipt' => true,
        'fences_released' => $fencesReleased,
        'public_outputs_redacted' => true,
        'host' => $host,
        'reverb' => $reverb,
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6),
    ], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (Throwable $failure) {
    fwrite(STDERR, 'metrics fixture: exception-'.basename($failure->getFile()).'-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
