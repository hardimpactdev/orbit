<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\InstanceNodeServiceTarget;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Cache;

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
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'process-stop-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'process-stop-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']));
    Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'stop-free',
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/usr/bin/sleep', '60']],
        'restart_policy' => 'never',
        'desired_state' => 'running',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    $guarded = Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'stop-guarded',
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/usr/bin/sleep', '60']],
        'restart_policy' => 'never',
        'desired_state' => 'running',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    $project = Project::withoutEvents(fn () => Project::query()->create([
        'slug' => 'dep-app',
        'code' => 'DEP',
        'name' => 'Dep App',
        'repository_url' => 'https://example.invalid/dep-app.git',
        'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(fn () => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => 'default',
        'branch' => 'main',
        'status' => 'active',
        'checkout_path' => '/home/orbit/dep-app',
    ]));
    InstanceNodeServiceTarget::query()->create([
        'instance_id' => $instance->id,
        'node_id' => $node->id,
        'process_id' => $guarded->id,
        'protocol' => 'tcp',
        'port' => 8080,
        'host_env_key' => 'SVC_HOST',
        'port_env_key' => 'SVC_PORT',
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

    return [$response->getStatusCode(), $decoded, $response->headers->get('X-Orbit-Request-Id'), $response->getContent()];
}

$freeProc = Process::query()->where('name', 'stop-free')->sole();
$guardedProc = Process::query()->where('name', 'stop-guarded')->sole();

if ($mode === 'cross-replay') {
    $saved = Operation::query()->where('idempotency_key', 'process-stop-proof')->sole();
    $count = Operation::query()->count();
    [$status, $receipt] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", 'process-stop-proof');
    if ($status !== 202 || ($receipt['data']['id'] ?? null) !== $saved->id || Operation::query()->count() !== $count) {
        throw new RuntimeException('Cross-owner stop replay failed with HTTP '.$status);
    }
    echo "cross-replay=passed\n";
    exit;
}

if (in_array($mode, ['down', 'rollback'], true)) {
    [$status, $response, $requestId] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", 'process-stop-'.$mode);
    if ($status !== 202) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:stop')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Process stop Activity for '.$mode);
    }
    exit;
}

// 1. Peer refusal (403) and validation refusal (422 invalid Idempotency-Key) — each with 1 Activity.
[$peerStatus, $peerBody, $peerReq] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", content: '{}', peer: '127.0.0.2');
if ($peerStatus !== 403 || ($peerBody['error']['code'] ?? null) !== 'peer.identity_unknown') {
    throw new RuntimeException('Unexpected peer refusal '.$peerStatus);
}
if (Activity::query()->where('request_id', $peerReq)->where('command', 'process:stop')->count() !== 1) {
    throw new RuntimeException('Peer refusal Activity count differed.');
}

[$valStatus, $valBody, $valReq] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", str_repeat('a', 129));
if ($valStatus !== 422 || ($valBody['error']['code'] ?? null) !== 'validation.failed') {
    throw new RuntimeException('Unexpected validation refusal '.$valStatus.' '.($valBody['error']['code'] ?? ''));
}
if (Activity::query()->where('request_id', $valReq)->where('command', 'process:stop')->count() !== 1) {
    throw new RuntimeException('Validation refusal Activity count differed.');
}

// 2. Dependent Instance service endpoint guard (409 process.node_service_endpoint_in_use).
[$depStatus, $depBody, $depReq, $depRaw] = callApi($kernel, 'POST', "/api/v1/processes/{$guardedProc->id}/stop", 'process-stop-guarded');
if ($depStatus !== 409 || ($depBody['error']['code'] ?? null) !== 'process.node_service_endpoint_in_use') {
    throw new RuntimeException('Unexpected dependent guard '.$depStatus.' '.($depBody['error']['code'] ?? ''));
}
if (Activity::query()->where('request_id', $depReq)->where('command', 'process:stop')->count() !== 1) {
    throw new RuntimeException('Dependent guard Activity count differed.');
}

$guard = json_decode($depRaw, flags: JSON_THROW_ON_ERROR);
if ($guard->error->details != new stdClass) {
    throw new RuntimeException('Dependent guard details must be an empty JSON object.');
}
if (getenv('ORBIT_RUST_FAMILIES') === 'process') {
    // Exercise the guard on the private socket too, while the public stop remains on PHP.
    $curl = curl_init("http://127.0.0.1/api/v1/processes/{$guardedProc->id}/stop");
    curl_setopt_array($curl, [
        CURLOPT_UNIX_SOCKET_PATH => getenv('ORBIT_RUST_SOCKET'),
        CURLOPT_POSTFIELDS => '{}',
        CURLOPT_HTTPHEADER => ['Content-Type: application/json', 'X-Orbit-Ingress-Peer: 127.0.0.1'],
        CURLOPT_PROXY => '', CURLOPT_RETURNTRANSFER => true, CURLOPT_TIMEOUT => 15,
    ]);
    $raw = curl_exec($curl);
    if (! is_string($raw) || curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== $depStatus
        || json_decode($raw, flags: JSON_THROW_ON_ERROR) != $guard) {
        throw new RuntimeException('Rust and PHP returned different dependent guard JSON.');
    }
}

$lock = Cache::lock("orbit:process-runtime:{$freeProc->owner_id}:{$freeProc->id}", 3600);
if (! $lock->get()) {
    throw new RuntimeException('Could not hold the restart lease.');
}
try {
    [$busy, $refusal] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop");
    if ($busy !== 502 || $refusal['error']['code'] !== 'process.runtime_lock_failed'
        || $refusal['error']['details']['step'] !== 'lock-runtime' || Operation::query()->exists()) {
        throw new RuntimeException('Stop crossed the synchronous runtime lease.');
    }
} finally {
    $lock->release();
}

// 3. Admit stop on free Process, verify HTTP replay & MCP replay.
[$admission, $body, $admitRequest] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", 'process-stop-proof');
if ($admission !== 202) {
    throw new RuntimeException('Unexpected stop admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
if ($activity->subject_type !== Node::class || (int) $activity->subject_id !== $freeProc->owner_id || (int) $activity->target_node_id !== $freeProc->owner_id) {
    throw new RuntimeException('Process stop Activity recorded the wrong target.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', "/api/v1/processes/{$freeProc->id}/stop", 'process-stop-proof');
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'process-stop',
        'arguments' => ['process' => $freeProc->id, 'Idempotency-Key' => 'process-stop-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Process stop Operation: '.$mcpResponse->getContent());
}
if ($replay !== 202 || $again['data']['id'] !== $op['id']) {
    throw new RuntimeException('HTTP replay did not return the same Process stop Operation.');
}

$succeeded = Activity::query()->where('command', 'process:stop')->where('status', 'succeeded');
if ($succeeded->count() !== 3 || $succeeded->distinct()->count('request_id') !== 3) {
    throw new RuntimeException('Process stop succeeded Activity count differed: '.$succeeded->count());
}

$row = Operation::query()->findOrFail($op['id']);
$freeProc->refresh();
$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$opInput = $row->input;
ksort($opInput);

echo json_encode([
    'post' => $admission,
    'replay' => $replay,
    'mcp_replay' => true,
    'dependent_guard' => [
        'status' => $depStatus,
        'raw_json' => $depRaw,
    ],
    'operation' => $opOut,
    'input' => $opInput,
    'state' => $row->state,
    'process_status' => $freeProc->status->value,
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
