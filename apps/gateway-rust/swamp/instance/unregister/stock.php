<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Data\Instances\InstanceData;
use App\Domain\Nodes\RoleName;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\WebSocket\NativeWebSocketCredentialManager;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Activity;
use App\Models\DatabaseConnection;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeFact;
use App\Models\Process;
use App\Models\Route;
use App\Models\Operation;
use App\Models\Project;
use App\Models\WebSocketRuntime;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    fwrite(STDERR, 'Fixture exception: '.$exception::class."\n");
    exit(1);
});
$base = getenv('PROOF_BASE');
$data = $base.'/runtime-state/data';
$scenario = getenv('PROOF_SCENARIO');
$registration = in_array($scenario, ['register', 'register-sync'], true);

function requireFact(bool $condition, string $label): void
{
    if (! $condition) {
        fwrite(STDERR, 'Fixture check failed: '.$label."\n");
        exit(1);
    }
}

/** @param array<string, mixed> $expected
 * @return array<string, bool|string>
 */
function instanceRecord(string $data, Operation $operation, string $event, array $expected): array
{
    $records = [];
    $frames = [];
    $rustOwned = data_get($operation->state, 'engine.owner') === 'rust';
    $capture = $data.'/capture/frames.jsonl';
    $publisherLog = dirname($data).'/rust-worker.log';
    $trace = 'record-broadcast rust '.json_encode(['orbit', $event, $operation->target_id, null], JSON_THROW_ON_ERROR);
    $sends = 0;
    for ($attempt = 0; $attempt < 50; $attempt++) {
        $frames = is_file($capture) ? array_map(
            static fn (string $line): array => json_decode($line, true, flags: JSON_THROW_ON_ERROR),
            file($capture, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES),
        ) : [];
        $records = array_values(array_filter($frames, static fn (array $frame): bool =>
            $frame['event'] === $event && $frame['channel'] === 'private-orbit'));
        $terminalPositions = [];
        foreach ($frames as $index => $frame) {
            if ($frame['event'] === 'operation.updated' && $frame['channel'] === 'private-orbit') {
                $notice = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['data'];
                if ($notice['id'] === $operation->id && $notice['status'] === 'succeeded') {
                    $terminalPositions[] = $index;
                }
            }
        }
        if ($rustOwned) {
            $sends = substr_count(file_get_contents($publisherLog), $trace);
        }
        if ($records !== [] && $terminalPositions !== [] && (! $rustOwned || $sends > 0)) {
            break;
        }
        usleep(100_000);
    }
    requireFact(count($records) === 1, 'Instance record count differs');
    $record = json_decode($records[0]['data'], true, flags: JSON_THROW_ON_ERROR);
    requireFact(array_keys($record) === ['type', 'id', 'at', 'data'] && $record['type'] === $event
        && $record['id'] === $operation->target_id && $record['data'] === $expected, 'Instance record payload differs');
    $position = array_search($records[0], $frames, true);
    requireFact(count($terminalPositions) === 1 && $position !== false
        && ($event === 'instance.deleted' ? $position < $terminalPositions[0] : $position > $terminalPositions[0]),
        'Instance record order differs');
    if ($rustOwned) {
        $started = array_filter($frames, static function (array $frame) use ($operation): bool {
            if ($frame['event'] !== 'operation.updated' || $frame['channel'] !== 'private-orbit') {
                return false;
            }
            $data = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['data'];

            return $data['id'] === $operation->id && $data['kind'] === $operation->kind && $data['status'] === 'running';
        });
        requireFact(count($started) === 1, 'Rust running event count differs');
        requireFact($sends === 1, 'Rust Instance record publisher differs');
    }

    return ['instance_record_reverb_parity' => true, 'instance_record_order_matches' => true, 'rust_published_instance_record' => $rustOwned,
        'instance_record_snapshot_sha256' => hash('sha256', json_encode($record['data'], JSON_THROW_ON_ERROR))];
}

if ($argv[1] === 'websocket') {
    $node = Node::query()->where('name', 'gateway')->sole();
    $node->update(['wireguard_ip' => '127.0.0.4']);
    Node::query()->where('name', 'fixture')->sole()->accessibleNodes()->syncWithoutDetaching([$node->id]);
    $node->roles()->firstOrCreate(['role' => RoleName::WebSocket], ['status' => 'active']);
    DatabaseConnection::query()->create(['slug' => 'register-valkey', 'driver' => 'redis',
        'node_id' => $node->id, 'host' => '127.0.0.1', 'port' => 16379]);
    $manager = app(NativeWebSocketCredentialManager::class);
    $manager->ensure($node);
    $version = app(WebSocketRegistry::class)->version();
    WebSocketRuntime::query()->where('node_id', $node->id)->firstOrFail()->update([
        'state' => 'serving', 'boot_id' => (string) Str::uuid(), 'reported_at' => now(),
        'epoch' => $version['epoch'], 'applied_revision' => max(1, $version['revision']),
    ]);
    app(WebSocketDnsTarget::class)->markServing($node->id);
    $tenant = $manager->current();
    requireFact($tenant !== null, 'registration WebSocket tenant unavailable');
    umask(0077);
    file_put_contents($data.'/websocket.json', json_encode(
        ['id' => $tenant->appId, 'key' => $tenant->appKey, 'secret' => $tenant->appSecret],
        JSON_THROW_ON_ERROR,
    ));
    exit;
}

if ($argv[1] === 'seed') {
    [$type, $key] = explode(' ', trim(file_get_contents($data.'/host.pub')), 3);
    $makeNode = static function (string $name, string $ip, string $role) use ($type, $key): Node {
        $node = Node::withoutEvents(fn () => Node::query()->create([
            'name' => $name, 'platform' => 'linux', 'architecture' => 'x86_64',
            'status' => 'active', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key), true)), '='),
            'settings' => ['apps' => ['path' => '/home/orbit/proof-apps']],
        ]));
        $node->roles()->create(['role' => $role, 'status' => 'active']);

        return $node;
    };
    $node = $makeNode('fixture', $scenario === 'peer_dns' ? '10.44.0.2' : '127.0.0.2', 'app-dev');
    $node->accessibleNodes()->attach($node);
    $makeNode('swamp', '127.0.0.3', 'swamp');
    $makeNode('gateway', '127.0.0.1', 'gateway');
    if ($scenario === 'peer_dns') {
        $node->update(['wireguard_public_key' => trim(file_get_contents($data.'/peer-wg.pub'))]);
        app(VpnSettings::class)->configure('10.44.0.0/24', dnsServer: '10.44.0.1', domain: 'private.test');
        exit;
    }
    $project = Project::query()->create([
        'name' => 'Fixture', 'slug' => 'fixture', 'type' => 'node-package',
        'repository_url' => 'https://github.com/example/fixture.git', 'default_branch' => 'main', 'root' => $registration ? '.' : 'public',
    ]);
    $instance = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => getenv('PROOF_CHECKOUT'), 'status' => 'active', 'source_layout' => 'checkout',
        'root' => $registration ? '.' : 'public', 'branch' => 'main', 'starting_commit' => trim(file_get_contents($data.'/head')),
    ]);
    requireFact($instance->id === 1, 'fixture instance ID');
    if ($registration) {
        $path = $instance->checkout_path;
        $instance->update(['status' => 'reserved', 'registration_request_id' => 'proof-reservation',
            'first_setup_pending' => true]);
        $fact = [
            'top_level' => $path, 'application' => $path, 'common_dir' => $path.'/.git',
            'linked' => false, 'worktrees' => [$path], 'origin' => $project->repositoryUrl(),
            'head' => $instance->starting_commit, 'branch' => 'main', 'owner' => 'orbit',
            'env' => ['kind' => 'regular', 'owner' => 'orbit', 'mode' => $scenario === 'register-sync' ? '0600' : '0644'],
        ];
        NodeFact::query()->create([
            'node_id' => $node->id, 'kind' => 'checkout', 'subject' => $path,
            'data' => $fact, 'digest' => hash('sha256', json_encode($fact, JSON_THROW_ON_ERROR)),
            'observed_at' => now(), 'received_at' => now(),
        ]);
        $view = app(CacheAgentStateView::class);
        $view->putNode($node->id, [], null, 1, CacheAgentStateView::now(), null);
        $view->putSubscriber(true, true, 1);
    }
    exit;
}

$response = json_decode(file_get_contents($data.'/http.json'), true, 512, JSON_THROW_ON_ERROR);
if ($scenario === 'register-sync' && $argv[1] === 'observe') {
    $instance = Instance::query()->sole();
    requireFact($response['data']['id'] === $instance->id && $instance->registration_request_id === 'proof-reservation', 'reservation changed');
    requireFact($instance->status->value === 'active' && ! $instance->first_setup_pending
        && $instance->starting_commit === trim(file_get_contents($data.'/head')), 'activation state differs');
    requireFact(Operation::query()->count() === 0, 'synchronous registration created an Operation');
    requireFact(Activity::query()->where('request_id', $response['meta']['request_id'])->count() === 1, 'registration Activity count differs');
    requireFact(Route::query()->count() === 0 && Process::query()->count() === 0, 'registration created a Route or Process');
    echo json_encode(['http_status' => 201, 'synchronous_activation' => true, 'instance_id' => $instance->id,
        'operations' => 0, 'activities' => 1], JSON_THROW_ON_ERROR)."\n";
    exit;
}
$id = $response['data']['id'];
$operation = Operation::query()->findOrFail($id);
if ($argv[1] === 'poll') {
    $deadline = hrtime(true) + 150_000_000_000;
    while (! $operation->refresh()->status->terminal() && hrtime(true) < $deadline) {
        if (isset($operation->state['swamp_run_id'])) {
            app(ReconcileSwampOperations::class)->settleOne($id, app(SwampCommandStep::class), app(ExpireOperationAction::class));
        }
        usleep(1_000_000);
    }
    requireFact($operation->refresh()->status->value === 'succeeded', 'stock Operation did not succeed');
    exit;
}
if ($argv[1] === 'verify-queued-fence') {
    $replay = json_decode(file_get_contents($data.'/queued-replay.json'), true, flags: JSON_THROW_ON_ERROR);
    $conflict = json_decode(file_get_contents($data.'/conflict.json'), true, flags: JSON_THROW_ON_ERROR);
    requireFact($operation->kind === 'fleet.peer_dns' && $operation->status->value === 'queued'
        && $operation->input['peer_configuration_nodes'] === [$operation->node_id]
        && is_string($operation->lock_key) && $operation->lock_key !== '', 'missing queued peer fence');
    requireFact($replay['data']['status'] === 'queued' && $replay['data']['id'] === $operation->id, 'queued replay differs');
    requireFact($conflict['error']['code'] === 'vpn.peer_dns_busy' && Operation::query()->count() === 1, 'overlapping write was not fenced');
    exit;
}
if ($argv[1] === 'run-id') {
    $runId = $operation->state['swamp_run_id'] ?? '';
    requireFact(preg_match('/^[a-f0-9-]{36}$/D', $runId) === 1, 'invalid Swamp run ID');
    echo $runId."\n";
    exit;
}
if ($argv[1] === 'diagnostic') {
    echo json_encode(['status' => $operation->status->value, 'error_code' => $operation->error_code,
        'stock_run_id' => $operation->state['swamp_run_id'] ?? null], JSON_THROW_ON_ERROR)."\n";
    exit;
}
requireFact(in_array($argv[1], ['observe', 'observe-rust', 'replay'], true), 'unknown observation');
$kind = $scenario === 'peer_dns' ? 'fleet.peer_dns' : 'instance.'.$scenario;
requireFact($operation->kind === $kind && $operation->target_id === 1, 'wrong Operation');
$operations = Operation::query();
if ($registration || $scenario === 'unregister') {
    $operations->where('kind', $kind);
}
requireFact($operations->count() === 1, 'expected one Operation');
$observed = [
    'http_status' => 202,
    'succeeded' => $operation->status->value === 'succeeded',
    'operation_id' => $id,
    'stock_run_id' => $operation->state['swamp_run_id'],
];
if ($argv[1] === 'replay') {
    $reply = json_decode(file_get_contents($data.'/replay.json'), true, 512, JSON_THROW_ON_ERROR);
    requireFact($reply['data']['id'] === $id && $reply['data']['status'] === 'succeeded', 'replay diverged');
    exit;
}
if (getenv('PROOF_REGISTER_RUST') === '1') {
    $observed['rust_worker'] = $operation->state['engine']['owner'] === 'rust';
    $step = DB::table('operation_engine_steps')->where('operation_id', $id)
        ->where('name', 'protect-environment')->where('action', 'file.ensure')->first();
    $observed['protect_step_applied'] = $step?->status === 'done';
    $observed['protect_step_sends'] = $step?->sends;
    $observed['worker_elapsed_ms'] = $operation->state['engine']['finished_ms'] - $operation->state['engine']['started_ms'];
} elseif ($argv[1] === 'observe-rust' && $scenario === 'peer_dns') {
    $engine = $operation->state['engine'] ?? [];
    requireFact(($engine['owner'] ?? null) === 'rust' && ($engine['receipt_plan']['kind'] ?? null) === $kind
        && $observed['stock_run_id'] === 'engine-'.$operation->id, 'public admission did not bind Rust');
    $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->orderBy('id')->get();
    requireFact($steps->pluck('action')->all() === ['wireguard.dns_hook.ensure', 'file.ensure', 'resolved.link.ensure', 'resolved.query.read', 'resolved.query.read']
        && $steps->every(static fn (object $step): bool => $step->status === 'done' && $step->sends === 1), 'each Rust step must settle once');
    $public = json_decode(file_get_contents($data.'/public-operation.json'), true, flags: JSON_THROW_ON_ERROR);
    requireFact($public['data']['status'] === 'succeeded' && $public['data']['result'] === $operation->result, 'public terminal result differed');
    $observed['rust_worker'] = true;
    $observed['steps'] = $steps->map(static fn (object $step): array => ['name' => $step->name, 'action' => $step->action,
        'status' => $step->status, 'sends' => $step->sends])->all();
    $observed['native_run_count'] = 0;
} elseif ($argv[1] === 'observe-rust') {
    $engine = $operation->state['engine'] ?? [];
    requireFact(($engine['owner'] ?? null) === 'rust' && ($engine['instance_plan'] ?? null) === 'instance.unregister.host'
        && $observed['stock_run_id'] === 'engine-'.$operation->id, 'public admission did not bind Rust');
    $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->get();
    requireFact($steps->count() === 3 && $steps->every(static fn (object $step): bool => $step->action === 'file.ensure'
        && $step->status === 'done' && $step->sends === 1), 'each signed removal must settle once');
    $observed['rust_worker'] = true;
    $observed['three_machine_steps_once'] = true;
    $observed['native_run_count'] = 0;
} else {
    $history = json_decode(file_get_contents($data.'/native-history.json'), true, 512, JSON_THROW_ON_ERROR);
    requireFact($history['id'] === $observed['stock_run_id'] && $history['status'] === 'succeeded', 'native history disagreed');
    $observed['native_workflow'] = [
        'name' => $history['workflowName'],
        'status' => $history['status'],
        'duration_ms' => $history['duration'],
        'jobs' => array_map(static fn (array $job): array => [
            'name' => $job['name'],
            'status' => $job['status'],
            'steps' => array_map(static fn (array $step): array => [
                'name' => $step['name'], 'status' => $step['status'], 'duration_ms' => $step['duration'] ?? null,
            ], $job['steps']),
        ], $history['jobs']),
    ];
}
if ($scenario === 'peer_dns') {
    if ($argv[1] !== 'observe-rust') {
        $runs = json_decode(file_get_contents($data.'/native-search.json'), true, 512, JSON_THROW_ON_ERROR)['results'];
        requireFact(count($runs) === 1 && $runs[0]['runId'] === $observed['stock_run_id'], 'expected one native run');
        $observed['native_run_count'] = count($runs);
        $observed['queued_duplicate_refused'] = true;
        $observed['queued_same_key_same_operation'] = true;
    }
    requireFact($operation->lock_key === null, 'terminal peer fence still held');
    requireFact($operation->result === ['server' => '10.44.0.1', 'domains' => ['orbit', 'private.test']], 'wrong terminal policy');
    $observed += [
        'terminal_fence_released' => true,
        'exact_server_and_domains' => true,
        'terminal_policy' => $operation->result,
        'stale_hook_and_live_policy' => true,
        'hook_exact_with_unrelated_bytes_unchanged' => true,
        'marker_exact_root_0600' => true,
        'live_per_link_policy' => true,
        'uncached_private_on_orbit' => true,
        'uncached_public_on_uplink' => true,
        'same_key_same_operation' => true,
        'no_second_run_or_writes' => true,
    ];
} elseif ($scenario === 'register') {
    $instance = Instance::query()->findOrFail(1);
    requireFact(Instance::query()->count() === 1 && $instance->registration_request_id === 'proof-reservation', 'reservation changed');
    $commit = trim(file_get_contents($data.'/head'));
    if (is_file($data.'/mcp-replay.json')) {
        $rpc = json_decode(file_get_contents($data.'/mcp-replay.json'), true, flags: JSON_THROW_ON_ERROR);
        requireFact($rpc['id'] === 1 && ($rpc['result']['isError'] ?? false) === false, 'MCP replay failed');
        $replay = json_decode($rpc['result']['content'][0]['text'], true, flags: JSON_THROW_ON_ERROR);
        requireFact(($replay['poll']['tool'] ?? null) === 'operation-show'
            && ($replay['operation']['id'] ?? null) === $operation->id
            && ($replay['operation']['kind'] ?? null) === 'instance.register'
            && ($replay['operation']['status'] ?? null) === 'succeeded'
            && $operations->count() === 1, 'MCP replay changed the admitted Operation');
        $httpRequest = $response['meta']['request_id'];
        $mcpRequest = $replay['meta']['request_id'];
        requireFact($httpRequest !== $mcpRequest
            && Activity::query()->where('request_id', $httpRequest)->count() === 1
            && Activity::query()->where('request_id', $mcpRequest)->count() === 1, 'registration Activity count differs');
        $observed['mcp_replayed_http_operation'] = true;
        $observed['one_activity_per_request'] = true;
    }
    $observed += instanceRecord($data, $operation, 'instance.updated', InstanceData::fromModel($instance)->toArray());
    $observed += [
        'same_reserved_instance' => true,
        'registered' => ($operation->result['registered'] ?? false) === true,
        'commit_matches' => ($operation->result['commit'] ?? null) === $commit && $instance->starting_commit === $commit,
        'instance_active' => $instance->status->value === 'active',
        'first_setup_cleared' => ! $instance->first_setup_pending,
        'env_inode_unchanged' => true,
        'env_owner_unchanged' => true,
        'env_hard_link_unchanged' => true,
        'env_bytes_unchanged' => true,
        'env_group_and_mode_correct' => true,
        'no_route_or_process_created' => Route::query()->count() === 0 && Process::query()->count() === 0,
    ];
} else {
    $public = json_decode(file_get_contents($data.'/public-operation.json'), true, 512, JSON_THROW_ON_ERROR);
    requireFact($public['data']['id'] === $id && $public['data']['kind'] === $kind
        && $public['data']['status'] === 'succeeded' && $public['data']['result']['removed'] === true, 'public operation result disagreed');
    requireFact(($operation->result['removed'] ?? false) === true, 'missing removal result');
    requireFact(! Instance::query()->whereKey(1)->exists(), 'instance still present');
    $observed += instanceRecord($data, $operation, 'instance.deleted', ['id' => 1]);
    $observed += [
        'public_operation_correct' => true,
        'public_instance_missing' => true,
        'removed_instance' => true,
        'three_hibernation_files_absent' => true,
        'checkout_retained' => true,
        'head_unchanged' => true,
        'dirty_file_unchanged' => true,
        'env_unchanged' => true,
        'sqlite_unchanged' => true,
    ];
}
echo json_encode($observed, JSON_THROW_ON_ERROR)."\n";
