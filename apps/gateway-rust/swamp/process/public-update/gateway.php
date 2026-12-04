<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;

[$script, $checkout, $mode] = $argv;
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();
// These scripts run outside Artisan. An assertion must fail the Swamp step.
set_exception_handler(static function (Throwable $error): never {
    fwrite(STDERR, $error::class.' at '.basename($error->getFile()).':'.$error->getLine().PHP_EOL);
    exit(1);
});

if ($mode === 'worker') {
    $directory = dirname(getenv('DB_DATABASE'));
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'process-update-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'process-update-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']));
    Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'update-systemd',
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/usr/bin/sleep', '60']],
        'restart_policy' => 'never',
        'desired_state' => 'stopped',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'update-docker',
        'runtime' => 'docker',
        'working_directory' => null,
        'runtime_config' => ['image' => 'alpine:3.20', 'command' => ['/bin/sleep', '60'], 'environment' => [], 'ports' => [], 'volumes' => []],
        'restart_policy' => 'never',
        'desired_state' => 'stopped',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    exit;
}

$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url, ?string $key = null, ?string $content = null, string $peer = '127.0.0.1'): array
{
    $headers = ['REMOTE_ADDR' => $peer, 'HTTP_ACCEPT' => 'application/json'];
    if ($key !== null) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = $key;
        $content ??= '{}';
    }
    if ($content !== null) {
        $headers['CONTENT_TYPE'] = 'application/json';
    }
    $request = Request::create($url, $method, server: $headers, content: $content);
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);

    $decoded = json_decode($response->getContent(), true);
    if (! is_array($decoded)) {
        throw new RuntimeException('Non-JSON response '.$response->getStatusCode().': '.substr($response->getContent(), 0, 500));
    }

    return [$response->getStatusCode(), $decoded, $response->headers->get('X-Orbit-Request-Id')];
}

$systemdProc = Process::query()->where('name', 'update-systemd')->sole();
$dockerProc = Process::query()->where('name', 'update-docker')->sole();
$secret = 'update-env-secret-sentinel';
$updatePayload = [
    'command' => ['/usr/bin/sleep', '120'],
    'restart_policy' => 'on-failure',
];
$updateJson = json_encode($updatePayload, JSON_THROW_ON_ERROR);
$dockerJson = json_encode([
    'command' => ['/bin/sleep', '120'],
    'environment' => ['DB_SECRET' => $secret],
], JSON_THROW_ON_ERROR);

if ($mode === 'cross-replay') {
    $saved = Operation::query()->where('idempotency_key', 'process-update-systemd')->sole();
    $count = Operation::query()->count();
    [$status, $receipt] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}", 'process-update-systemd', $updateJson);
    if ($status !== 202 || ($receipt['data']['id'] ?? null) !== $saved->id || Operation::query()->count() !== $count) {
        throw new RuntimeException('Cross-owner update replay failed with HTTP '.$status);
    }
    echo "cross-replay=passed\n";
    exit;
}

if (in_array($mode, ['down', 'rollback'], true)) {
    $body = json_encode(['command' => ['/usr/bin/sleep', $mode === 'down' ? '150' : '180']], JSON_THROW_ON_ERROR);
    [$status, $response, $requestId] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}", 'process-update-'.$mode, $body);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'process.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:update')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Process update Activity for '.$mode);
    }
    exit;
}

[$queryStatus, $queryError] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}?name=query-rename", content: '{}');
if ($queryStatus !== 422 || ! isset($queryError['error']['details']['name'])) {
    throw new RuntimeException('Process update ignored the immutable name in the query.');
}

// 1. Peer refusal (403) and validation refusal (422 immutable name) — each with 1 Activity.
foreach ([
    [403, 'peer.identity_unknown', $updateJson, '127.0.0.2'],
    [422, 'validation.failed', '{"name":"renamed"}', '127.0.0.1'],
] as [$expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}", content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Process update refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:update')->count() !== 1) {
        throw new RuntimeException('Process update refusal Activity count differed.');
    }
}

if (getenv('ORBIT_RUST_FAMILIES') === 'process') {
    // Qualification finishes before the Node work check holds the writer past the relay cutoff.
    $directory = getenv('ORBIT_HOME');
    $deadline = (int) (microtime(true) * 1000) + 2000;
    file_put_contents($directory.'/delay-admission', (string) $deadline);
    $curl = curl_init("http://127.0.0.1/api/v1/processes/{$systemdProc->id}");
    curl_setopt_array($curl, [
        CURLOPT_UNIX_SOCKET_PATH => getenv('ORBIT_RUST_SOCKET'),
        CURLOPT_CUSTOMREQUEST => 'PATCH', CURLOPT_POSTFIELDS => $updateJson, CURLOPT_HTTPHEADER => [
            'Content-Type: application/json', 'X-Orbit-Ingress-Peer: 127.0.0.1',
            'X-Orbit-Admission-Deadline-Ms: '.$deadline, 'Idempotency-Key: expired-update',
        ],
        CURLOPT_PROXY => '', CURLOPT_RETURNTRANSFER => true, CURLOPT_TIMEOUT => 12,
    ]);
    $raw = curl_exec($curl);
    unlink($directory.'/delay-admission');
    if (! is_string($raw) || curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 503
        || json_decode($raw, flags: JSON_THROW_ON_ERROR)->error->code !== 'process.target_unavailable'
        || ! is_file($directory.'/admission-waiting') || Operation::query()->exists()
        || $systemdProc->fresh()->restart_policy !== 'never' || $systemdProc->fresh()->status->value !== 'active') {
        fprintf(STDERR, "Expired update HTTP %d, writer reached %d, Operations %d.\n",
            curl_getinfo($curl, CURLINFO_RESPONSE_CODE), is_file($directory.'/admission-waiting'), Operation::query()->count());
        throw new RuntimeException('Expired Process update did not roll back its Operation and Process state.');
    }
}

// 2. Admit systemd Process update, verify HTTP replay & MCP replay.
[$admission, $body, $admitRequest] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}", 'process-update-systemd', $updateJson);
if ($admission !== 202) {
    throw new RuntimeException('Unexpected systemd update '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
if ($activity->subject_type !== Node::class || (int) $activity->subject_id !== $systemdProc->owner_id || (int) $activity->target_node_id !== $systemdProc->owner_id) {
    throw new RuntimeException('Process update Activity recorded the wrong target.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'PATCH', "/api/v1/processes/{$systemdProc->id}", 'process-update-systemd', $updateJson);
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'process-update',
        'arguments' => ['process' => $systemdProc->id, ...$updatePayload, 'Idempotency-Key' => 'process-update-systemd'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Process update Operation: '.$mcpResponse->getContent());
}
if ($replay !== 202 || $again['data']['id'] !== $op['id']) {
    throw new RuntimeException('HTTP replay did not return the same Process update Operation.');
}

// 3. Admit Docker Process update with secret environment -> verify redaction.
[$dockerStatus, $dockerBody] = callApi($kernel, 'PATCH', "/api/v1/processes/{$dockerProc->id}?restart_policy=always", 'process-update-docker', $dockerJson);
if ($dockerStatus !== 202) {
    throw new RuntimeException('Unexpected docker update '.$dockerStatus.' '.($dockerBody['error']['code'] ?? '').' '.($dockerBody['error']['message'] ?? ''));
}

// 4. Verify Activity counts & secret redaction.
$succeeded = Activity::query()->where('command', 'process:update')->where('status', 'succeeded');
if ($succeeded->count() !== 4 || $succeeded->distinct()->count('request_id') !== 4) {
    throw new RuntimeException('Process update succeeded Activity count differed: '.$succeeded->count());
}
foreach (Activity::query()->where('command', 'process:update')->get() as $activity) {
    $encoded = json_encode($activity->properties, JSON_THROW_ON_ERROR);
    if (str_contains($encoded, $secret)) {
        throw new RuntimeException('Activity leaked Process update environment secret.');
    }
}

$systemdOp = Operation::query()->findOrFail($op['id']);
$dockerOp = Operation::query()->findOrFail($dockerBody['data']['id']);
$systemdProc->refresh();
$dockerProc->refresh();
if ($dockerProc->restart_policy !== 'always') {
    throw new RuntimeException('Process update did not persist the query restart policy.');
}

$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$systemdInput = $systemdOp->input;
ksort($systemdInput);
$dockerInput = $dockerOp->input;
ksort($dockerInput);

echo json_encode([
    'patch' => $admission,
    'replay' => $replay,
    'mcp_replay' => true,
    'docker_patch' => $dockerStatus,
    'operation' => $opOut,
    'systemd_input' => $systemdInput,
    'systemd_state' => $systemdOp->state,
    'docker_input' => $dockerInput,
    'docker_state' => $dockerOp->state,
    'systemd_process' => [
        'status' => $systemdProc->status->value,
        'restart_policy' => $systemdProc->restart_policy,
        'runtime_config' => $systemdProc->runtime_config,
    ],
    'docker_process' => [
        'status' => $dockerProc->status->value,
        'runtime_config' => $dockerProc->runtime_config,
    ],
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
