<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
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
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'process-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'process-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']));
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

$node = Node::query()->where('name', 'process-proof')->sole();
$secret = 'process-env-secret-sentinel';
$systemdPayload = [
    'target_type' => 'node',
    'target_id' => $node->id,
    'name' => 'proof-worker',
    'runtime' => 'systemd',
    'command' => ['/usr/bin/sleep', '60'],
    'working_directory' => '/tmp',
    'restart_policy' => 'never',
    'start' => false,
];
if ($mode === 'route-domain') {
    $project = Project::withoutEvents(fn () => Project::query()->create([
        'slug' => 'process-route', 'code' => 'PRT', 'name' => 'Process Route',
        'repository_url' => 'https://example.invalid/process-route.git', 'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(fn () => Instance::query()->forceCreate([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'branch' => 'main', 'branch_override' => 'feature/process-proof',
        'status' => 'active', 'provisioning_step' => 'active', 'checkout_path' => '/home/orbit/process-route',
    ]));
    $route = Route::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'domain' => 'process-route.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending',
    ]);
    $instance->routes()->attach($route->id, ['position' => 0]);
    $route->update(['status' => 'active']);
    $payload = [...$systemdPayload, 'name' => 'by-domain', 'target_type' => 'instance', 'target_id' => $route->domain];
    [$status, $body] = callApi($kernel, 'POST', '/api/v1/processes', 'domain-create', json_encode($payload, JSON_THROW_ON_ERROR));
    if ($status !== 202 || Operation::query()->findOrFail($body['data']['id'])->node_id !== $node->id
        || Process::query()->where('name', 'by-domain')->sole()->owner_id !== $instance->id) {
        throw new RuntimeException('Development domain admission failed with HTTP '.$status.' '.($body['error']['code'] ?? ''));
    }
    $payload = [...$payload, 'name' => 'by-id', 'target_id' => $instance->id];
    [$status, , $requestId] = callApi($kernel, 'POST', '/api/v1/processes', 'instance-create', json_encode($payload, JSON_THROW_ON_ERROR));
    $activity = Activity::query()->where('request_id', $requestId)->sole();
    if ($status !== 202 || $activity->subject_type !== $instance->getMorphClass() || $activity->subject_id !== $instance->id
        || $activity->target_node_id !== $node->id || $activity->properties->get('source_layout') !== $instance->source_layout
        || $activity->properties->get('branch_override') !== 'feature/process-proof') {
        throw new RuntimeException('Process Activity lost its Instance source layout or branch override.');
    }
    echo "domain=passed\n";
    exit;
}
$dockerPayload = [
    'target_type' => 'node',
    'target_id' => $node->id,
    'name' => 'proof-docker',
    'runtime' => 'docker',
    'image' => 'alpine:3.20',
    'command' => ['/bin/sleep', '60'],
    'environment' => ['API_SECRET' => $secret],
    'restart_policy' => 'never',
    'start' => false,
];

$systemdJson = json_encode($systemdPayload, JSON_THROW_ON_ERROR);

if ($mode === 'cross-replay') {
    $saved = Operation::query()->where('idempotency_key', 'process-create-systemd')->sole();
    $count = Operation::query()->count();
    [$status, $receipt] = callApi($kernel, 'POST', '/api/v1/processes', 'process-create-systemd', $systemdJson);
    if ($status !== 202 || ($receipt['data']['id'] ?? null) !== $saved->id || Operation::query()->count() !== $count) {
        throw new RuntimeException('Cross-owner create replay failed with HTTP '.$status);
    }
    echo "cross-replay=passed\n";
    exit;
}

if (in_array($mode, ['down', 'rollback'], true)) {
    $rollbackPayload = json_encode([...$systemdPayload, 'name' => 'proof-'.$mode], JSON_THROW_ON_ERROR);
    [$status, $response, $requestId] = callApi($kernel, 'POST', '/api/v1/processes', 'process-create-'.$mode, $rollbackPayload);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'process.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:create')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Process create Activity for '.$mode);
    }
    exit;
}


$dockerJson = json_encode($dockerPayload, JSON_THROW_ON_ERROR);

// The private qualifier may accept an integer representation the public owner lookup did not resolve.
if (getenv('ORBIT_RUST_FAMILIES') === 'process') {
    Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'ungranted', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'public_ssh_host' => '127.0.0.3', 'wireguard_ip' => '127.0.0.3',
    ]));
    $denied = json_encode([...$systemdPayload, 'target_id' => '+'.$node->id], JSON_THROW_ON_ERROR);
    [$status, $response] = callApi($kernel, 'POST', '/api/v1/processes', content: $denied, peer: '127.0.0.3');
    if ($status !== 403 || $response['error']['code'] !== 'node_access.required' || Operation::query()->exists() || Process::query()->exists()) {
        throw new RuntimeException('Qualified Process node was not protected by its access grant.');
    }
}

// 1. Peer refusal (403) and validation refusal (422) — each with exactly 1 Activity.
foreach ([
    [403, 'peer.identity_unknown', $systemdJson, '127.0.0.2'],
    [422, 'validation.failed', '{"target_type":"node","target_id":'.$node->id.',"name":"BAD NAME"}', '127.0.0.1'],
] as [$expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'POST', '/api/v1/processes', content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Process create refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:create')->count() !== 1) {
        throw new RuntimeException('Process create refusal Activity count differed.');
    }
}

if (getenv('ORBIT_RUST_FAMILIES') === 'process') {
    // Qualification finishes before the Node work check holds the writer past the relay cutoff.
    $directory = getenv('ORBIT_HOME');
    $deadline = (int) (microtime(true) * 1000) + 2000;
    file_put_contents($directory.'/delay-admission', (string) $deadline);
    $curl = curl_init("http://127.0.0.1/api/v1/processes");
    curl_setopt_array($curl, [
        CURLOPT_UNIX_SOCKET_PATH => getenv('ORBIT_RUST_SOCKET'),
        CURLOPT_CUSTOMREQUEST => 'POST', CURLOPT_POSTFIELDS => $systemdJson, CURLOPT_HTTPHEADER => [
            'Content-Type: application/json', 'X-Orbit-Ingress-Peer: 127.0.0.1',
            'X-Orbit-Admission-Deadline-Ms: '.$deadline, 'Idempotency-Key: expired-create',
        ],
        CURLOPT_PROXY => '', CURLOPT_RETURNTRANSFER => true, CURLOPT_TIMEOUT => 12,
    ]);
    $raw = curl_exec($curl);
    unlink($directory.'/delay-admission');
    if (! is_string($raw) || curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 503
        || json_decode($raw, flags: JSON_THROW_ON_ERROR)->error->code !== 'process.target_unavailable'
        || ! is_file($directory.'/admission-waiting') || Operation::query()->exists()
        || Process::query()->exists()) {
        fprintf(STDERR, "Expired create HTTP %d, writer reached %d, Operations %d.\n",
            curl_getinfo($curl, CURLINFO_RESPONSE_CODE), is_file($directory.'/admission-waiting'), Operation::query()->count());
        throw new RuntimeException('Expired Process create did not roll back its Operation and Process state.');
    }
}

// 2. Admit systemd Process, verify HTTP replay & MCP replay.
[$admission, $body, $admitRequest] = callApi($kernel, 'POST', '/api/v1/processes', 'process-create-systemd', $systemdJson);
if ($admission !== 202) {
    throw new RuntimeException('Unexpected systemd admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
if ($activity->subject_type !== Node::class || (int) $activity->subject_id !== $node->id || (int) $activity->target_node_id !== $node->id) {
    throw new RuntimeException('Process create Activity recorded the wrong target.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', '/api/v1/processes', 'process-create-systemd', $systemdJson);
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'process-create',
        'arguments' => [...$systemdPayload, 'Idempotency-Key' => 'process-create-systemd'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Process create Operation: '.$mcpResponse->getContent());
}
if ($replay !== 202 || $again['data']['id'] !== $op['id']) {
    throw new RuntimeException('HTTP replay did not return the same Process create Operation.');
}

// 3. Duplicate name with different config -> 409 process.name_taken.
[$conflict, $conflictBody] = callApi(
    $kernel,
    'POST',
    '/api/v1/processes',
    'process-create-conflict',
    json_encode([...$systemdPayload, 'command' => ['/usr/bin/sleep', '90']], JSON_THROW_ON_ERROR),
);
if ($conflict !== 409 || ($conflictBody['error']['code'] ?? null) !== 'process.name_taken') {
    throw new RuntimeException('Unexpected spec conflict '.$conflict.' '.($conflictBody['error']['code'] ?? ''));
}

// A query-only required field reaches validation; JSON takes precedence for duplicate names.
$dockerQuery = $dockerPayload;
unset($dockerQuery['runtime']);
$dockerJson = json_encode($dockerQuery, JSON_THROW_ON_ERROR);
// 4. Admit Docker Process with secret environment -> verify Activity redaction!
[$dockerStatus, $dockerBody] = callApi($kernel, 'POST', '/api/v1/processes?runtime=docker&name=query-shadow', 'process-create-docker', $dockerJson);
if ($dockerStatus !== 202) {
    throw new RuntimeException('Unexpected docker admission '.$dockerStatus.' '.($dockerBody['error']['code'] ?? '').' '.($dockerBody['error']['message'] ?? ''));
}

// 5. Verify Activity counts & secret redaction.
$succeeded = Activity::query()->where('command', 'process:create')->where('status', 'succeeded');
if ($succeeded->count() !== 4 || $succeeded->distinct()->count('request_id') !== 4) {
    throw new RuntimeException('Process create succeeded Activity count differed: '.$succeeded->count());
}
foreach (Activity::query()->where('command', 'process:create')->get() as $activity) {
    $encoded = json_encode($activity->properties, JSON_THROW_ON_ERROR);
    if (str_contains($encoded, $secret)) {
        throw new RuntimeException('Activity leaked Process environment secret.');
    }
}

$systemdOp = Operation::query()->findOrFail($op['id']);
$dockerOp = Operation::query()->findOrFail($dockerBody['data']['id']);
$systemdProc = Process::query()->where('name', 'proof-worker')->sole();
$dockerProc = Process::query()->where('name', 'proof-docker')->sole();

$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$systemdInput = $systemdOp->input;
ksort($systemdInput);
$dockerInput = $dockerOp->input;
ksort($dockerInput);

echo json_encode([
    'post' => $admission,
    'replay' => $replay,
    'mcp_replay' => true,
    'conflict' => $conflict,
    'docker_post' => $dockerStatus,
    'operation' => $opOut,
    'systemd_input' => $systemdInput,
    'systemd_state' => $systemdOp->state,
    'docker_input' => $dockerInput,
    'docker_state' => $dockerOp->state,
    'systemd_process' => [
        'name' => $systemdProc->name,
        'runtime' => $systemdProc->runtime->value,
        'desired_state' => $systemdProc->desired_state->value,
        'status' => $systemdProc->status->value,
        'working_directory' => $systemdProc->working_directory,
        'runtime_config' => $systemdProc->runtime_config,
    ],
    'docker_process' => [
        'name' => $dockerProc->name,
        'runtime' => $dockerProc->runtime->value,
        'desired_state' => $dockerProc->desired_state->value,
        'status' => $dockerProc->status->value,
        'runtime_config' => $dockerProc->runtime_config,
    ],
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
