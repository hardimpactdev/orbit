<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Schedule;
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
config([
    'swamp.run_token' => trim(file_get_contents(getenv('SWAMP_SERVER_TOKEN_FILE'))),
    'swamp.ssh_public_key' => trim((string) getenv('SCHEDULE_PROOF_SSH_PUBKEY')),
]);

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
    $parts = preg_split('/\s+/', trim((string) getenv('SCHEDULE_PROOF_SSH_PUBKEY')));
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'schedule-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
        'ssh_host_key_type' => $parts[0], 'ssh_host_key' => $parts[1],
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'swamp', 'status' => 'active']));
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

$node = Node::query()->sole();
$secret = 'create-secret-sentinel-value';
$payload = [
    'target_type' => 'node',
    'target_id' => $node->id,
    'name' => 'create-proof',
    'calendar' => '0 0 1 1 *',
    'command' => "printf '$secret'",
    'start' => true,
];
$json = json_encode($payload, JSON_THROW_ON_ERROR);

if ($mode === 'calendar-rejection') {
    $invalid = json_encode([...$payload, 'name' => 'rejected-calendar', 'calendar' => 'invalid cron expression'], JSON_THROW_ON_ERROR);
    [$status, $response] = callApi($kernel, 'POST', '/api/v1/schedules', content: $invalid);
    $failed = Schedule::query()->where('name', 'rejected-calendar')->sole();
    if ($status !== 422 || $response['error']['code'] !== 'schedule.calendar_invalid'
        || $failed->status->value !== 'failed' || ! $failed->swamp_workflow_id) {
        throw new RuntimeException('Calendar rejection lost the published workflow.');
    }
    [$status] = callApi($kernel, 'DELETE', "/api/v1/schedules/{$failed->id}", 'destroy-failed');
    if ($status !== 202 || Schedule::query()->find($failed->id) !== null) {
        throw new RuntimeException('Destroy did not remove the failed Schedule.');
    }
    echo $failed->id;
    exit;
}

if ($mode === 'disable' || $mode === 'recreate') {
    $schedule = Schedule::query()->where('name', 'create-proof')->sole();
    [$status, $body] = $mode === 'disable'
        ? callApi($kernel, 'POST', "/api/v1/schedules/{$schedule->id}/disable", 'race-disable')
        : callApi($kernel, 'POST', '/api/v1/schedules?timeout_seconds=60', 'race-create', $json);
    if ($status !== 202 || $schedule->fresh()->desired_timer_state->value !== 'disabled') {
        throw new RuntimeException("Concurrent $mode failed with HTTP $status");
    }
    if ($mode === 'recreate') {
        $op = Operation::query()->findOrFail($body['data']['id']);
        if ($op->input['desired'] !== 'disabled' || $schedule->fresh()->swamp_workflow_id !== $schedule->swamp_workflow_id) {
            throw new RuntimeException('Create republished stale Schedule state.');
        }
    }
    echo "$mode=passed\n";
    exit;
}

if (in_array($mode, ['down', 'rollback', 'rotated'], true)) {
    $rollbackPayload = json_encode([...$payload, 'name' => 'create-'.$mode], JSON_THROW_ON_ERROR);
    [$status, $response, $requestId] = callApi($kernel, 'POST', '/api/v1/schedules', 'schedule-create-'.$mode, $rollbackPayload);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'schedule.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'schedule:create')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Schedule create Activity for '.$mode);
    }
    echo "$mode=passed\n";
    exit;
}

foreach ([
    [403, 'peer.identity_unknown', $json, '127.0.0.2'],
    [422, 'validation.failed', '{"unexpected":true}', '127.0.0.1'],
] as [$expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'POST', '/api/v1/schedules', content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Schedule create refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'schedule:create')->count() !== 1) {
        throw new RuntimeException('Schedule create refusal Activity count differed.');
    }
}

$project = Project::withoutEvents(fn () => Project::query()->create([
    'slug' => 'schedule-app', 'code' => 'SCH', 'name' => 'Schedule App',
    'repository_url' => 'https://example.invalid/schedule.git', 'default_branch' => 'main',
]));
$instance = Instance::withoutEvents(fn () => Instance::query()->create([
    'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'branch' => 'main',
    'status' => 'active', 'checkout_path' => '/home/orbit/schedule-app', 'branch_override' => null,
]));
[$status, , $requestId] = callApi($kernel, 'POST', '/api/v1/schedules', content: json_encode([
    'target_type' => 'instance', 'target_id' => $instance->id,
], JSON_THROW_ON_ERROR));
$activity = Activity::query()->where('request_id', $requestId)->sole();
if ($status !== 422 || $activity->subject_type !== $instance->getMorphClass() || $activity->subject_id !== $instance->id
    || $activity->target_node_id !== $node->id || $activity->properties->get('source_layout') !== $instance->source_layout
    || ! $activity->properties->has('branch_override') || $activity->properties->get('branch_override') !== null) {
    throw new RuntimeException('Schedule Activity lost its Instance source layout or nullable branch override.');
}

[$admission, $body, $admitRequest] = callApi($kernel, 'POST', '/api/v1/schedules?timeout_seconds=60', 'schedule-create-proof', $json);
if ($admission !== 202) {
    throw new RuntimeException('Unexpected admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
$schedule = Schedule::query()->where('name', 'create-proof')->sole();
if ($schedule->timeout_seconds !== 60) {
    throw new RuntimeException('Schedule create lost the query timeout.');
}
$identity = ['id' => $schedule->id, 'target_type' => 'node', 'target_id' => $node->id];
if ($activity->properties->get('schedule') != $identity) {
    throw new RuntimeException('Schedule create Activity lost the Schedule identity.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', '/api/v1/schedules?timeout_seconds=60', 'schedule-create-proof', $json);
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'schedule-create',
        'arguments' => [...$payload, 'Idempotency-Key' => 'schedule-create-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Schedule create Operation: '.$mcpResponse->getContent());
}
[$conflict, $conflictBody] = callApi($kernel, 'POST', '/api/v1/schedules', 'schedule-create-conflict', json_encode([...$payload, 'timeout_seconds' => 121], JSON_THROW_ON_ERROR));
if ($conflict !== 409 || ($conflictBody['error']['code'] ?? null) !== 'schedule.retry_conflict') {
    throw new RuntimeException('Unexpected spec conflict '.$conflict.' '.($conflictBody['error']['code'] ?? ''));
}
[$read, $compact] = callApi($kernel, 'GET', '/api/v1/operations/'.$op['id']);
if ($replay !== 202 || $again['data']['id'] !== $op['id'] || $read !== 200 || $compact['data']['result'] !== ['ready' => true]) {
    throw new RuntimeException('Replay or compact Operation read differed');
}
$activities = Activity::query()->where('command', 'schedule:create')->where('status', 'succeeded');
if ($activities->count() !== 3 || $activities->distinct()->count('request_id') !== 3) {
    throw new RuntimeException('Schedule create admission and retry Activity count differed: '.$activities->count());
}
foreach (Activity::query()->where('command', 'schedule:create')->get() as $activity) {
    $encoded = json_encode($activity->properties, JSON_THROW_ON_ERROR);
    if (str_contains($encoded, $secret) || str_contains($encoded, '0 0 1 1 *')) {
        throw new RuntimeException('Activity leaked private Schedule command or calendar.');
    }
}
$row = Operation::query()->findOrFail($op['id']);
$schedule = Schedule::query()->where('name', 'create-proof')->sole();
if (! is_string($schedule->swamp_workflow_id) || $schedule->swamp_workflow_id === '') {
    throw new RuntimeException('Schedule workflow id missing after Swamp publish.');
}
$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
$opInput = $row->input;
unset($opInput['id']);
echo json_encode([
    'schedule_id' => $schedule->id,
    'activity_target' => [$activity->subject_type, $activity->subject_id, $activity->target_node_id],
    'post' => $admission, 'replay' => $replay, 'mcp_replay' => true, 'conflict' => $conflict, 'read' => $read,
    'operation' => $opOut, 'input' => $opInput, 'state' => $row->state, 'version' => $row->operation_version,
    'schedule_status' => $schedule->status->value, 'desired' => $schedule->desired_timer_state->value,
    'trigger' => $schedule->trigger->value, 'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR);
