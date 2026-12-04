<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;

[$script, $checkout, $mode] = $argv;
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();

if ($mode === 'worker') {
    $directory = dirname(getenv('DB_DATABASE'));
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'process-destroy-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    app(ExtensionStore::class)->set('ai-router', true);
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'process-destroy-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']));
    Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'destroy-free',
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
        'name' => 'destroy-rollback',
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
        'name' => AiRouterProcess::NAME,
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/usr/local/bin/orbit-agent', 'service', 'ai-router-collector']],
        'restart_policy' => 'always',
        'desired_state' => 'running',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    app(AiRouterState::class)->enable($node->id, 'cache', 'https://router.example.test', 'fixture-key', 'fixture-read', 'fixture-control');
    exit;
}

$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url, ?string $key = null, ?string $content = null, string $peer = '127.0.0.1'): array
{
    $headers = ['REMOTE_ADDR' => $peer, 'HTTP_ACCEPT' => 'application/json'];
    if ($key !== null) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = $key;
        if ($method !== 'DELETE') {
            $content ??= '{}';
        }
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

$freeProc = Process::query()->where('name', 'destroy-free')->first();
$rollbackProc = Process::query()->where('name', 'destroy-rollback')->sole();
$collectorProc = Process::query()->where('name', AiRouterProcess::NAME)->sole();

if (in_array($mode, ['down', 'rollback'], true)) {
    [$status, $response, $requestId] = callApi($kernel, 'DELETE', "/api/v1/processes/{$rollbackProc->id}", 'process-destroy-'.$mode);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'process.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:destroy')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Process destroy Activity for '.$mode);
    }
    exit;
}

// 1. Peer refusal (403) and validation refusal (422 invalid instance) — each with 1 Activity.
foreach ([
    [403, 'peer.identity_unknown', null, '127.0.0.2'],
    [422, 'validation.failed', '{"instance":"not-an-int"}', '127.0.0.1'],
] as [$expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'DELETE', "/api/v1/processes/{$freeProc->id}", content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Process destroy refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:destroy')->count() !== 1) {
        throw new RuntimeException('Process destroy refusal Activity count differed.');
    }
}

// 2. Installed ProcessRemovalGuard denial (AI Router collector) — byte-equal to PHP, 1 Activity!
[$guardStatus, $guardBody, $guardReq, $guardRaw] = callApi($kernel, 'DELETE', "/api/v1/processes/{$collectorProc->id}", 'process-destroy-collector');
if ($guardStatus !== 409 || ($guardBody['error']['code'] ?? null) !== 'process.required_by_ai_router') {
    throw new RuntimeException('Unexpected guard denial '.$guardStatus.' '.($guardBody['error']['code'] ?? ''));
}
if (Activity::query()->where('request_id', $guardReq)->where('command', 'process:destroy')->count() !== 1) {
    throw new RuntimeException('Guard denial Activity count differed.');
}

if (getenv('ORBIT_RUST_FAMILIES') === 'process') {
    // Let qualification succeed, then hold the Node wait check past the cutoff inside the admission writer.
    $directory = getenv('ORBIT_HOME');
    $before = Operation::query()->count();
    touch($directory.'/delay-admission');
    $deadline = (int) (microtime(true) * 1000) + 1800;
    $curl = curl_init("http://127.0.0.1/api/v1/processes/{$freeProc->id}");
    curl_setopt_array($curl, [
        CURLOPT_UNIX_SOCKET_PATH => getenv('ORBIT_RUST_SOCKET'),
        CURLOPT_CUSTOMREQUEST => 'DELETE', CURLOPT_HTTPHEADER => [
            'X-Orbit-Ingress-Peer: 127.0.0.1', 'X-Orbit-Destroy-Deadline-Ms: '.$deadline,
            'Idempotency-Key: destroy-expired',
        ],
        CURLOPT_PROXY => '', CURLOPT_RETURNTRANSFER => true, CURLOPT_TIMEOUT => 8,
    ]);
    $raw = curl_exec($curl);
    unlink($directory.'/delay-admission');
    if (! is_string($raw) || curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 503
        || json_decode($raw, flags: JSON_THROW_ON_ERROR)->error->code !== 'process.target_unavailable'
        || ! is_file($directory.'/admission-waiting') || Operation::query()->count() !== $before
        || $freeProc->fresh()->status->value !== 'active') {
        throw new RuntimeException(sprintf('Expired destroy returned %d (%s), wait reached %d, Operations %d -> %d, Process status %s.',
            curl_getinfo($curl, CURLINFO_RESPONSE_CODE), is_string($raw) ? (json_decode($raw)->error->code ?? 'none') : 'none',
            is_file($directory.'/admission-waiting'), $before, Operation::query()->count(), $freeProc->fresh()->status->value));
    }
}

// 3. Admit destroy on free Process, verify HTTP replay & MCP replay.
$freeId = $freeProc->id;
[$admission, $body] = callApi($kernel, 'DELETE', "/api/v1/processes/{$freeId}", 'process-destroy-proof');
if ($admission !== 202) {
    throw new RuntimeException('Unexpected destroy admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$op = $body['data'];
$freeProc->refresh();
$statusAfterAdmit = $freeProc->status->value;

[$replay, $again] = callApi($kernel, 'DELETE', "/api/v1/processes/{$freeId}", 'process-destroy-proof');
if ($replay !== 202 || $again['data']['id'] !== $op['id']) {
    throw new RuntimeException('HTTP replay did not return the same Process destroy Operation.');
}

// 4. Simulate completed Process row deletion, verify post-deletion HTTP & MCP replay and fresh-key 404!
$freeProc->delete();
[$postDelHttp, $postDelBody] = callApi($kernel, 'DELETE', "/api/v1/processes/{$freeId}", 'process-destroy-proof');
if ($postDelHttp !== 202 || $postDelBody['data']['id'] !== $op['id']) {
    throw new RuntimeException('Post-deletion HTTP replay failed: '.$postDelHttp);
}
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'process-destroy',
        'arguments' => ['process' => $freeId, 'Idempotency-Key' => 'process-destroy-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('Post-deletion MCP replay failed: '.$mcpResponse->getContent());
}
[$afterMissing] = callApi($kernel, 'DELETE', "/api/v1/processes/{$freeId}", 'process-destroy-fresh-after');
if ($afterMissing !== 404) {
    throw new RuntimeException('Expected 404 for fresh destroy after deletion, got '.$afterMissing);
}

$succeeded = Activity::query()->where('command', 'process:destroy')->where('status', 'succeeded');
if ($succeeded->count() !== 4 || $succeeded->distinct()->count('request_id') !== 4) {
    throw new RuntimeException('Process destroy succeeded Activity count differed: '.$succeeded->count());
}

$row = Operation::query()->findOrFail($op['id']);
$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$opInput = $row->input;
ksort($opInput);

echo json_encode([
    'delete' => $admission,
    'replay' => $replay,
    'post_delete_http_replay' => $postDelHttp,
    'post_delete_mcp_replay' => true,
    'fresh_after_delete' => $afterMissing,
    'guard_denial' => [
        'status' => $guardStatus,
        'error' => json_decode($guardRaw, flags: JSON_THROW_ON_ERROR)->error,
    ],
    'process_status_after_admit' => $statusAfterAdmit,
    'operation' => $opOut,
    'input' => $opInput,
    'state' => $row->state,
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
