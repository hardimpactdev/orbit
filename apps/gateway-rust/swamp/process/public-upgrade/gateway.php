<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use App\Models\ProcessArtifact;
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
    $seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'process-upgrade-proof');
    file_put_contents($directory.'/worker.seed', $seed);
    $port = (int) getenv('NATS_FIXTURE_PORT');
    $public = NatsCredentials::publicKey($seed);
    file_put_contents($directory.'/nats.conf', "listen: 127.0.0.1:$port\nauthorization { users: [{ nkey: $public }] }\n");
    exit;
}

if ($mode === 'seed') {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'process-upgrade-proof', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '127.0.0.1', 'user' => 'orbit',
    ]));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'gateway', 'status' => 'active']));
    NodeRole::withoutEvents(fn () => NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']));
    $upgradable = Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'upgrade-demo',
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/opt/demo/current/demo-bin', '--serve']],
        'restart_policy' => 'on-failure',
        'desired_state' => 'running',
        'status' => 'active',
        'keep_alive' => false,
        'restart_on_deploy' => true,
    ]);
    ProcessArtifact::query()->create([
        'process_id' => $upgradable->id,
        'source' => 'github-release',
        'repository' => 'example/demo',
        'asset' => 'demo-{version}.tar.gz',
        'binary' => 'demo-bin',
        'version' => '1.2.3',
    ]);
    Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'upgrade-no-artifact',
        'runtime' => 'systemd',
        'working_directory' => '/tmp',
        'runtime_config' => ['command' => ['/usr/bin/sleep', '60']],
        'restart_policy' => 'never',
        'desired_state' => 'running',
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

$proc = Process::query()->where('name', 'upgrade-demo')->sole();
$noArtifact = Process::query()->where('name', 'upgrade-no-artifact')->sole();
$payload = ['version' => 'v1.2.3'];
$json = json_encode($payload, JSON_THROW_ON_ERROR);

if ($mode === 'cross-replay') {
    $saved = Operation::query()->where('idempotency_key', 'process-upgrade-proof')->sole();
    $count = Operation::query()->count();
    [$status, $receipt] = callApi($kernel, 'POST', "/api/v1/processes/{$proc->id}/upgrade", 'process-upgrade-proof', $json);
    if ($status !== 202 || ($receipt['data']['id'] ?? null) !== $saved->id || Operation::query()->count() !== $count) {
        throw new RuntimeException('Cross-owner upgrade replay failed with HTTP '.$status);
    }
    echo "cross-replay=passed\n";
    exit;
}

if (in_array($mode, ['down', 'rollback'], true)) {
    [$status, $response, $requestId] = callApi($kernel, 'POST', "/api/v1/processes/{$proc->id}/upgrade", 'process-upgrade-'.$mode, $json);
    $expected = $mode === 'down' ? 503 : 202;
    if ($status !== $expected || ($mode === 'down' && ($response['error']['code'] ?? null) !== 'process.gateway_unavailable')) {
        throw new RuntimeException('Unexpected '.$mode.' status '.$status.' '.($response['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:upgrade')->count() !== 1) {
        throw new RuntimeException('Expected exactly one Process upgrade Activity for '.$mode);
    }
    exit;
}

// 1. Peer refusal (403), validation refusal (422), version_unknown (422), artifact_missing (409).
foreach ([
    [$proc->id, 403, 'peer.identity_unknown', $json, '127.0.0.2'],
    [$proc->id, 422, 'validation.failed', '{}', '127.0.0.1'],
    [$proc->id, 422, 'process.version_unknown', '{"version":"not-a-semver!!"}', '127.0.0.1'],
    [$noArtifact->id, 409, 'process.artifact_missing', $json, '127.0.0.1'],
] as [$targetId, $expectedStatus, $expectedCode, $content, $peer]) {
    [$status, $refusal, $requestId] = callApi($kernel, 'POST', "/api/v1/processes/{$targetId}/upgrade", content: $content, peer: $peer);
    if ($status !== $expectedStatus || ($refusal['error']['code'] ?? null) !== $expectedCode) {
        throw new RuntimeException('Unexpected Process upgrade refusal '.$status.' '.($refusal['error']['code'] ?? ''));
    }
    if (Activity::query()->where('request_id', $requestId)->where('command', 'process:upgrade')->count() !== 1) {
        throw new RuntimeException('Process upgrade refusal Activity count differed.');
    }
}

// 2. Admit R1 unchanged upgrade (v1.2.3 -> 1.2.3), verify HTTP replay & MCP replay.
[$admission, $body, $admitRequest] = callApi($kernel, 'POST', "/api/v1/processes/{$proc->id}/upgrade", 'process-upgrade-proof', $json);
if ($admission !== 202) {
    throw new RuntimeException('Unexpected upgrade admission '.$admission.' '.($body['error']['code'] ?? '').' '.($body['error']['message'] ?? ''));
}
$activity = Activity::query()->where('request_id', $admitRequest)->sole();
if ($activity->subject_type !== Node::class || (int) $activity->subject_id !== $proc->owner_id || (int) $activity->target_node_id !== $proc->owner_id) {
    throw new RuntimeException('Process upgrade Activity recorded the wrong target.');
}
$op = $body['data'];
[$replay, $again] = callApi($kernel, 'POST', "/api/v1/processes/{$proc->id}/upgrade", 'process-upgrade-proof', $json);
$mcp = Request::create('/mcp', 'POST', server: [
    'REMOTE_ADDR' => '127.0.0.1',
    'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json',
], content: json_encode([
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => [
        'name' => 'process-upgrade',
        'arguments' => ['process' => $proc->id, ...$payload, 'Idempotency-Key' => 'process-upgrade-proof'],
    ],
], JSON_THROW_ON_ERROR));
$mcpResponse = $kernel->handle($mcp);
$kernel->terminate($mcp, $mcpResponse);
$mcpResult = json_decode($mcpResponse->getContent(), true, flags: JSON_THROW_ON_ERROR)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true, flags: JSON_THROW_ON_ERROR);
if ($mcpResponse->getStatusCode() !== 200 || ($mcpResult['isError'] ?? false)
    || ($mcpPayload['operation']['id'] ?? null) !== $op['id']) {
    throw new RuntimeException('MCP replay did not return the same Process upgrade Operation: '.$mcpResponse->getContent());
}
if ($replay !== 202 || $again['data']['id'] !== $op['id']) {
    throw new RuntimeException('HTTP replay did not return the same Process upgrade Operation.');
}

$succeeded = Activity::query()->where('command', 'process:upgrade')->where('status', 'succeeded');
if ($succeeded->count() !== 3 || $succeeded->distinct()->count('request_id') !== 3) {
    throw new RuntimeException('Process upgrade succeeded Activity count differed: '.$succeeded->count());
}

$row = Operation::query()->findOrFail($op['id']);
$opOut = $op;
unset($opOut['created_at'], $opOut['started_at'], $opOut['finished_at']);
ksort($opOut);
$opInput = $row->input;
ksort($opInput);

echo json_encode([
    'post' => $admission,
    'replay' => $replay,
    'mcp_replay' => true,
    'operation' => $opOut,
    'input' => $opInput,
    'result' => $row->result,
    'state' => $row->state,
    'operations' => Operation::query()->count(),
], JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT), "\n";
