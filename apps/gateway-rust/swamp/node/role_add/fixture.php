<?php

declare(strict_types=1);

use App\Actions\Nodes\RecordAgentClientsAction;
use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Models\Node;
use App\Models\Operation;
use App\Models\WebSocketApp;
use App\Models\WebSocketRuntime;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Broadcast;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $action, $case] = $argv;
if ($action === 'seed-bus') {
    echo NatsCredentials::newSeed();
    exit;
}
if ($action === 'worker-seed') {
    echo GatewayBus::gatewaySeed();
    exit;
}
if ($action === 'executor-ready') {
    try {
        app(RealtimeConnection::class)->configureBroadcasting();
        $connection = Broadcast::connection('reverb');
        $users = $connection->getPusher()->getPresenceUsers('presence-node.2')->users;
        $ids = array_map(static fn (object $user): string => $user->id, $users);
        exit(in_array('agent.2', $ids, true) && array_any($ids, static fn (string $id): bool => str_starts_with($id, 'gateway.')) ? 0 : 1);
    } catch (Throwable) {
        exit(1);
    }
}
if ($action === 'executor-seed') {
    $target = Node::query()->where('name', 'target')->sole();
    $secret = bin2hex(random_bytes(32));
    file_put_contents(getenv('HOME').'/agent-token', $secret);
    $target->forceFill(['ssh_host_fingerprint' => 'fixture', 'agent_secret_hash' => hash('sha256', $secret)])->saveQuietly();
    DB::table('database_connections')->insert([
        'slug' => 'executor-fixture-queue', 'driver' => 'redis', 'host' => '127.0.0.1', 'port' => 16379,
    ]);
    $pair = sodium_crypto_sign_keypair();
    file_put_contents('/etc/orbit/executor/gateway.pub', base64_encode(sodium_crypto_sign_publickey($pair))."\n");
    file_put_contents('/etc/orbit/executor/enabled', "proof\n");
    file_put_contents('/etc/orbit/executor/node', $target->id."\n");
    file_put_contents('/etc/orbit/executor/restore-threads', "16\n");
    echo base64_encode(sodium_crypto_sign_secretkey($pair));

    exit;
}
if ($action === 'seed-reverb') {
    $caller = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'realtime-gateway', 'wireguard_ip' => '127.0.0.4', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.4', 'user' => 'orbit',
    ]));
    if ($case === 'executor_proof') {
        $caller->accessibleNodes()->attach(Node::query()->where('name', 'caller')->sole());
    } elseif ($case === 'ssh_access_converge') {
        $caller->accessibleNodes()->attach(Node::query()->where('name', 'worker')->sole());
    } elseif ($case === 'gateway.release') {
        $caller->accessibleNodes()->attach(Node::query()->where('name', 'gateway')->sole());
    } elseif ($case === 'tool.apt_repository_remove') {
        $caller->accessibleNodes()->attach(Node::query()->where('name', 'proof')->sole());
    } else {
        $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);
    }
    $caller->roles()->create(['role' => 'websocket', 'status' => 'active']);
    (new WebSocketDnsTarget)->markServing($caller->id);
    $issued = (new WebSocketAppIssuer)->issue(WebSocketApp::GatewayName);
    WebSocketRuntime::create([
        'id' => (string) Str::uuid(), 'node_id' => $caller->id, 'slot' => 'default',
        'registry_token' => Str::random(64), 'required' => true, 'boot_id' => (string) Str::uuid(),
        'epoch' => (new WebSocketRegistry)->version()['epoch'], 'applied_revision' => 1,
        'state' => 'serving', 'reported_at' => now(),
    ]);
    echo 'REVERB_APP_ID=', escapeshellarg($issued->app_id), PHP_EOL;
    echo 'REVERB_APP_KEY=', escapeshellarg($issued->key), PHP_EOL;
    echo 'REVERB_APP_SECRET=', escapeshellarg($issued->secret), PHP_EOL;
    exit;
}
if ($action === 'bus-config') {
    echo str_replace('/var/lib/nats', getenv('TMPDIR').'/jetstream', GatewayBus::config());
    exit;
}
if ($action === 'bus-setup') {
    app(EngineBus::class)->setup();
    EngineBus::connect(realtime: true)->api('STREAM.INFO.EVENTS');
    exit;
}

if ($action === 'seed') {
    $makeNode = static fn (string $name, string $address): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name, 'wireguard_ip' => $address, 'status' => 'active',
            'platform' => 'linux', 'architecture' => 'x86_64',
            'public_ssh_host' => $address, 'user' => 'orbit',
        ])
    );
    $caller = $makeNode('caller', '127.0.0.1');
    $node = $makeNode('target', '127.0.0.2');
    $neighbor = $makeNode('neighbor', '127.0.0.3');
    $makeNode('inactive', '127.0.0.5')->forceFill(['status' => 'provisioning'])->saveQuietly();
    $caller->accessibleNodes()->attach($node->id);
    if ($case === 'executor_proof') {
        $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);

        exit;
    }
    $neighbor->roles()->create(['role' => 'agent', 'status' => 'active']);
    app(RecordAgentClientsAction::class)->execute($neighbor, ['grok']);
    if ($case !== 'role_add') {
        $node->roles()->create(['role' => 'agent', 'status' => 'active']);
        app(RecordAgentClientsAction::class)->execute($node, ['claude']);
    }
    if ($case === 'role_remove') {
        $node->forceFill(['primary_agent' => true])->saveQuietly();
    }

    exit;
}

if ($action === 'hold' || $action === 'release') {
    $id = Node::query()->where('name', 'target')->sole()->id;
    $hold = 'node:'.$id;
    if ($action === 'hold') {
        // Use a negative fixture ID so this competing writer does not change receipt numbering.
        DB::table('operations')->insert([
            'id' => -1, 'operation_version' => 1, 'child_versions' => '[]', 'kind' => 'node.converge',
            'target_type' => 'node', 'target_id' => $id, 'node_id' => $id, 'lock_key' => $hold,
            'status' => 'running', 'sequence' => 1, 'attempts' => 0, 'input' => '{}', 'state' => '{}',
            'created_at' => now(), 'updated_at' => now(),
        ]);
    } else {
        DB::table('operations')->where('id', -1)->where('lock_key', $hold)->delete();
    }
    exit;
}

$observe = static function (string $name): array {
    $node = Node::query()->where('name', $name)->sole();
    $setting = app(SettingRepository::class)->get(new SettingScope(SettingScopeType::Node, $node->id), 'agent.clients');
    $assignment = $node->roles()->where('role', 'agent')->first();

    return [
        'id' => $node->id,
        'assignment' => $assignment === null ? null : ['id' => $assignment->id, 'status' => $assignment->status->value],
        'clients' => $setting === null ? null : json_decode($setting, true, flags: JSON_THROW_ON_ERROR),
        'primary_agent' => $node->primary_agent,
    ];
};

if (getenv('PROOF_OWNER') === 'rust' && $case !== 'role_converge' && ! GatewayBus::enabled()) {
    try {
        app(RustFirewallNotices::class)->relay();
    } catch (Throwable $exception) {
        fwrite(STDERR, $exception::class.': '.$exception->getMessage().PHP_EOL);
        exit(1);
    }
}

$events = null;
if (GatewayBus::enabled()) {
    $client = EngineBus::connect(realtime: true);
    $state = $client->api('STREAM.INFO.EVENTS')->state;
    $events = [];
    for ($sequence = $state->first_seq; $state->messages > 0 && $sequence <= $state->last_seq; $sequence++) {
        $message = $client->api('STREAM.MSG.GET.EVENTS', ['seq' => $sequence])->message;
        if ($message->subject === 'orbit.events.node.updated') {
            $events[] = json_decode(base64_decode($message->data, true), true, flags: JSON_THROW_ON_ERROR);
        }
    }
}

echo json_encode([
    ...($events === null ? [] : ['jetstream_events' => $events]),
    'target' => $observe('target'),
    'neighbor' => $observe('neighbor'),
    'operations' => Operation::query()->orderBy('id')->get()->map(static fn (Operation $operation): array => [
        'id' => $operation->id,
        'kind' => $operation->kind,
        'status' => $operation->status->value,
        'result' => $operation->result,
        'fingerprint' => $operation->idempotency_fingerprint,
        'lock_key' => $operation->lock_key,
        'operation_version' => $operation->operation_version,
        'owner' => $operation->state['owner'] ?? 'php',
        'native_run' => isset($operation->state['swamp_run_id']),
    ])->all(),
    'jobs' => DB::table('jobs')->count(),
    'engine_steps' => DB::table('operation_engine_steps')->count(),
], JSON_THROW_ON_ERROR);
