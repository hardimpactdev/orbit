<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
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
config(['swamp.run_token' => trim(file_get_contents(getenv('SWAMP_SERVER_TOKEN_FILE')))]);
$id = '55ef0acc-8d20-416f-9080-473422752da6';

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
    Schedule::query()->create([
        'id' => $id, 'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id,
        'name' => 'disable proof', 'calendar' => '0 0 1 1 *', 'command' => 'printf fixture',
        'desired_timer_state' => 'enabled', 'trigger' => 'swamp', 'status' => 'active',
    ]);

    exit;
}

$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url, ?string $key = null): array
{
    $headers = ['REMOTE_ADDR' => '127.0.0.1', 'HTTP_ACCEPT' => 'application/json'];
    if ($key !== null) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = $key;
        $headers['CONTENT_TYPE'] = 'application/json';
    }
    $request = Request::create($url, $method, server: $headers, content: $key === null ? null : '{}');
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);

    return [$response->getStatusCode(), json_decode($response->getContent(), true, flags: JSON_THROW_ON_ERROR)];
}

$path = "/api/v1/schedules/$id/disable";
if (in_array($mode, ['rust-disable', 'php-disable'], true)) {
    [$status, $response] = callApi($kernel, 'POST', $path, 'schedule-concurrent-'.$mode);
    if ($status !== 202) {
        throw new RuntimeException('Unexpected concurrent disable '.$status.' '.($response['error']['code'] ?? ''));
    }
    echo json_encode($response['data']['input']['desired'], JSON_THROW_ON_ERROR);
    exit;
}

[$admission, $body] = callApi($kernel, 'POST', $path, 'schedule-disable-proof');
if ($admission !== 202) {
    throw new RuntimeException('Unexpected admission '.$admission.' '.($body['error']['code'] ?? ''));
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', $path, 'schedule-disable-proof');
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'schedule-disable',
        'arguments' => ['schedule' => $id, 'Idempotency-Key' => 'schedule-disable-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Schedule Operation.');
}
[$read, $compact] = callApi($kernel, 'GET', '/api/v1/operations/'.$op['id']);
if ($replay !== 202 || $again['data']['id'] !== $op['id'] || $read !== 200 || $compact['data']['result'] !== ['ready' => true]) {
    throw new RuntimeException('Replay or compact Operation read differed');
}
$row = Operation::query()->findOrFail($op['id']);
$schedule = Schedule::query()->findOrFail($id);
unset($op['created_at'], $op['started_at'], $op['finished_at']);
echo json_encode([
    'post' => $admission, 'replay' => $replay, 'mcp_replay' => true, 'read' => $read, 'operation' => $op,
    'state' => $row->state, 'version' => $row->operation_version,
    'schedule_status' => $schedule->status->value, 'desired' => $schedule->desired_timer_state->value,
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR);
