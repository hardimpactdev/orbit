<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;

[$script, $checkout, $mode] = $argv;
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();

if ($mode === 'worker') {
    $directory = dirname(getenv('DB_DATABASE'));
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'schedule-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'schedule-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'swamp', 'status' => 'active']));
    Schedule::query()->create([
        'id' => '44444444-4444-4444-8444-444444444444',
        'target_type' => Node::class,
        'target_id' => $node->id,
        'host_node_id' => $node->id,
        'name' => 'run-proof',
        'calendar' => '0 0 1 1 *',
        'command' => "printf 'run-proof-command'",
        'timeout_seconds' => 120,
        'trigger' => 'swamp',
        'desired_timer_state' => 'enabled',
        'status' => 'active',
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

$id = '44444444-4444-4444-8444-444444444444';

if (in_array($mode, ['down', 'rollback'], true)) {
    [$status, $response, $requestId] = callApi($kernel, 'POST', "/api/v1/schedules/$id/run", 'schedule-run-'.$mode);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'schedule.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'schedule:run')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Schedule run Activity for '.$mode);
    }
    exit;
}

foreach ([
    [403, 'peer.identity_unknown', '{}', '127.0.0.2'],
    [422, 'validation.failed', '{"unexpected":true}', '127.0.0.1'],
] as [$expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'POST', "/api/v1/schedules/$id/run", content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Schedule run refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'schedule:run')->count() !== 1) {
        throw new RuntimeException('Schedule run refusal Activity count differed.');
    }
}

$targetId = Schedule::query()->findOrFail($id)->target_id;
[$admission, $body, $admitRequest] = callApi($kernel, 'POST', "/api/v1/schedules/$id/run", 'schedule-run-proof');
if ($admission !== 202) {
    throw new RuntimeException('Unexpected admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
$scheduleIdentity = $activity->properties->get('schedule');
if (($scheduleIdentity['id'] ?? null) !== $id || ($scheduleIdentity['target_type'] ?? null) !== 'node'
    || ($scheduleIdentity['target_id'] ?? null) !== $targetId) {
    throw new RuntimeException('Schedule run Activity lost its bound Schedule.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', "/api/v1/schedules/$id/run", 'schedule-run-proof');
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'schedule-run',
        'arguments' => ['schedule' => $id, 'Idempotency-Key' => 'schedule-run-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Schedule run Operation: '.$mcpResponse->getContent());
}
[$read, $compact] = callApi($kernel, 'GET', '/api/v1/operations/'.$op['id']);
if ($replay !== 202 || $again['data']['id'] !== $op['id'] || $read !== 200 || $compact['data']['status'] !== 'queued') {
    throw new RuntimeException('Replay or compact Operation read differed');
}
$activities = Activity::query()->where('command', 'schedule:run')->where('status', 'succeeded');
if ($activities->count() !== 3 || $activities->distinct()->count('request_id') !== 3) {
    throw new RuntimeException('Schedule run admission and retry Activity count differed: '.$activities->count());
}
$row = Operation::query()->findOrFail($op['id']);
$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$inputOut = $row->input;
ksort($inputOut);
echo json_encode([
    'operation' => $opOut,
    'state' => $row->state,
    'input' => $inputOut,
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
