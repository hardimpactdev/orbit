<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Operations\OperationBroadcaster;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\WebSocket\WebSocketCredentialManager;
use App\Domain\WebSocket\WebSocketCredentials;
use App\Infrastructure\Activity\ActivityShutdownFinalizer;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Engine\RustRouterUnsetNotices;
use App\Infrastructure\Tasks\RustTaskCancelEffects;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Activity;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Broadcasting\Broadcaster;
use Illuminate\Foundation\Http\Events\RequestHandled;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Routing\Route;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Broadcast;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Queue;
use Illuminate\Testing\TestResponse;
use Tests\Support\NatsTestClient;

uses(LazilyRefreshDatabase::class);

/** Stands in for Reverb: every event it is asked to send lands in `$sent`, in order. */
function reverb_recorder(bool $failing = false): object
{
    $reverb = new class($failing) implements Broadcaster
    {
        /** @var list<array{type: string, id: int|string, channels: list<string>, sequence: int|null}> */
        public array $sent = [];

        public function __construct(public bool $failing) {}

        public function auth($request): never
        {
            throw new LogicException('Not used.');
        }

        public function validAuthenticationResponse($request, $result): never
        {
            throw new LogicException('Not used.');
        }

        public function broadcast(array $channels, $event, array $payload = []): void
        {
            if ($this->failing) {
                throw new RuntimeException('Reverb is unreachable.');
            }

            $this->sent[] = [
                'type' => $event, 'id' => $payload['id'],
                'channels' => array_map(static fn ($channel): string => (string) $channel, $channels),
                'sequence' => $payload['data']['sequence'] ?? null,
            ];
        }
    };

    app()->instance(WebSocketCredentialManager::class, new class implements WebSocketCredentialManager
    {
        public function ensure(Node $node): never
        {
            throw new LogicException('Not used.');
        }

        public function current(): WebSocketCredentials
        {
            return new WebSocketCredentials('app', 'key', 'secret', '10.44.0.5');
        }

        public function purge(Node $node, bool $runtimeStopped = false): void {}
    });
    Broadcast::extend('reverb', static fn (): Broadcaster => $reverb);

    return $reverb;
}

function broadcast_node(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => $ip,
        'wireguard_ip' => $ip, 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-host-key',
    ]));
}

/** @return array{0: TestResponse, 1: int} The response of a firewall:allow, and how many events had gone out when the kernel finished handling it. */
function allow_port_counting_sent(object $reverb): array
{
    test()->mock(NodeReadBus::class)->shouldReceive('capabilities')
        ->andReturn(['actions' => ['ufw.ensure_rule'], 'features' => []]);
    test()->mock(MachineBus::class)->shouldReceive('publishStart')->andReturnNull();
    $caller = broadcast_node('operator', '10.44.0.9');
    $target = broadcast_node('app-dev', '10.44.0.2');
    $caller->accessibleNodes()->attach($target->id);
    $sentBeforeResponse = null;
    Event::listen(RequestHandled::class, function () use ($reverb, &$sentBeforeResponse): void {
        $sentBeforeResponse = count($reverb->sent);
    });

    $response = test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
        ->postJson("/api/v1/nodes/{$target->id}/firewall-rules/allow", ['port' => '8080', 'protocol' => 'tcp']);

    return [$response, $sentBeforeResponse ?? -1];
}

describe('record events of a request', function (): void {
    it('go out after the response of a command admission, not inside it', function (): void {
        Queue::fake([StartAdmittedSwampRun::class]);
        $reverb = reverb_recorder();

        [$response, $sentBeforeResponse] = allow_port_counting_sent($reverb);

        $response->assertStatus(202);
        Queue::assertNotPushed(StartAdmittedSwampRun::class);

        expect($sentBeforeResponse)->toBe(0)
            ->and(array_column($reverb->sent, 'type'))->toContain('activity.created', 'operation.created', 'operation.updated', 'activity.updated');
    });

    it('keep the order of one record, so the sequence of an operation never goes down', function (): void {
        Queue::fake([StartAdmittedSwampRun::class]);
        $reverb = reverb_recorder();

        [$response, $sentBeforeResponse] = allow_port_counting_sent($reverb);
        $response->assertStatus(202);
        expect($sentBeforeResponse)->toBe(0);
        Queue::assertNotPushed(StartAdmittedSwampRun::class);

        $types = array_column($reverb->sent, 'type');
        $operationId = Operation::query()->value('id');
        $sequences = array_column(array_filter($reverb->sent, static fn (array $event): bool => $event['type'] === 'operation.updated'
            && $event['channels'] === ['private-operation.'.$operationId]), 'sequence');
        expect(array_search('activity.created', $types, true))->toBeLessThan(array_search('operation.created', $types, true))
            ->and(array_search('activity.updated', $types, true))->toBeGreaterThan(array_search('operation.created', $types, true))
            ->and($sequences)->not->toBeEmpty()
            ->and($sequences)->toBe(collect($sequences)->sort()->values()->all());
    });

    it('are not lost when a terminating callback changes a record after the response', function (): void {
        $reverb = reverb_recorder();
        $late = Operation::query()->create(['kind' => 'firewall.allow', 'target_type' => 'node_firewall', 'target_id' => 1, 'node_id' => null,
            'status' => OperationStatus::Queued, 'state' => [], 'input' => [], 'sequence' => 1]);
        app()->terminating(fn () => app(OperationBroadcaster::class)->created($late));

        allow_port_counting_sent($reverb);

        $last = $reverb->sent[array_key_last($reverb->sent)];
        expect([$last['type'], $last['id']])->toBe(['operation.created', $late->id]);
    });

    it('never fail the request when Reverb is unreachable', function (): void {
        $reverb = reverb_recorder(failing: true);

        [$response] = allow_port_counting_sent($reverb);

        $response->assertStatus(202);
        expect(Operation::query()->count())->toBe(1);
    });
});

it('goes out at once from work that no HTTP request carries, such as a queue job', function (): void {
    $reverb = reverb_recorder();
    $node = broadcast_node('app-dev', '10.44.0.2');
    $operation = Operation::query()->create(['kind' => 'firewall.allow', 'target_type' => 'node_firewall', 'target_id' => $node->id, 'node_id' => $node->id,
        'status' => OperationStatus::Queued, 'state' => [], 'input' => [], 'sequence' => 1]);

    app(OperationBroadcaster::class)->created($operation);

    expect(array_column($reverb->sent, 'type'))->toBe([RecordEventType::OperationCreated->value]);
});

it('sends the notice of an Activity that a fatal error ended at once, because the application never terminates then', function (): void {
    $reverb = reverb_recorder();
    app('request')->setRouteResolver(static fn (): Route => new Route('POST', 'x', []));
    $activity = Activity::query()->create(['log_name' => 'commands', 'description' => 'firewall:allow', 'event' => 'command', 'properties' => [],
        'request_id' => 'req-1', 'command' => 'firewall:allow', 'status' => 'running']);

    ActivityShutdownFinalizer::arm($activity)->finalize();

    expect(array_column($reverb->sent, 'type'))->toBe(['activity.updated']);
});

it('stamps a record event at its commit, not at the delayed send after the response', function (): void {
    Event::fake([RecordBroadcast::class]);
    request()->setRouteResolver(static fn (): Route => new Route('GET', 'api/v1/nodes', []));
    Carbon::setTestNow(Carbon::parse('2026-11-18 12:00:00'));

    DB::transaction(fn () => app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeDeleted, 7, ['id' => 7]));
    Carbon::setTestNow(Carbon::parse('2026-11-18 12:00:10'));
    Event::assertNotDispatched(RecordBroadcast::class);
    app()->terminate();

    Event::assertDispatched(RecordBroadcast::class, static fn (RecordBroadcast $event): bool => $event->at === '2026-11-18T12:00:00+00:00');
});

it('delivers the committed orbit envelope to both transports through a JetStream outage', function (bool $unreachable): void {
    $client = NatsTestClient::install();
    $client->unreachable = $unreachable;
    Event::fake([RecordBroadcast::class]);
    DB::transaction(function () use ($client): void {
        app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, 'n1', ['sequence' => 8]);
        expect($client->requests)->toBe([]);
    });
    Event::assertDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->broadcastWith()
        === json_decode($client->requests['orbit.events.node.updated']->body, true));
    if ($unreachable) {
        app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeDeleted, 'n1', []);
        Event::assertDispatchedTimes(RecordBroadcast::class, 2);
        expect(array_keys($client->requests))->toBe(['orbit.events.node.updated']);
    }
})->with([false, true]);

it('keeps rollback and private operation events off the record stream', function (): void {
    $client = NatsTestClient::install();
    Event::fake([RecordBroadcast::class]);
    DB::beginTransaction();
    app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, 4, []);
    DB::rollBack();
    app(RecordEventBroadcaster::class)->broadcast(RecordEventType::OperationUpdated, 9, [], 'operation.9');
    expect($client->requests)->toBe([]);
    Event::assertDispatchedTimes(RecordBroadcast::class, 1);
});

it('delivers to the Reverb event dispatcher before attempting JetStream', function (): void {
    $client = NatsTestClient::install();
    $client->unreachable = true;
    $seen = null;
    Event::listen(RecordBroadcast::class, function () use ($client, &$seen): void {
        $seen = array_keys($client->requests);
    });
    app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, 7, []);
    expect($seen)->toBe([])->and($client->requests)->toHaveKey('orbit.events.node.updated');
});

it('relays each committed Rust role snapshot once through both Gateway broadcasters', function (): void {
    $reverb = reverb_recorder();
    $client = NatsTestClient::install();
    $node = broadcast_node('role-target', '10.44.0.2');
    $assignment = ['id' => 17, 'role' => 'agent', 'status' => 'active', 'failed_step' => null, 'error_code' => null];
    $envelopes = [];
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$envelopes): void {
        $envelopes[] = $event->broadcastWith();
    });

    foreach ([[true, [$assignment]], [false, []]] as [$primary, $assignments]) {
        DB::table('rust_firewall_notices')->insert([
            'type' => 'node.updated', 'fleet' => true,
            'notice' => json_encode(['id' => $node->id, 'primary_agent' => $primary, 'assignments' => $assignments], JSON_THROW_ON_ERROR),
        ]);
    }

    $relay = app(RustFirewallNotices::class);
    $relay->relay();
    $relay->relay();

    expect(array_column($reverb->sent, 'type'))->toBe(['node.updated', 'node.updated'])
        ->and(array_column($reverb->sent, 'channels'))->toBe([['private-orbit'], ['private-orbit']])
        ->and(array_column(array_column($envelopes, 'data'), 'assignments'))->toBe([[$assignment], []])
        ->and(array_column(array_column($envelopes, 'data'), 'primary_agent'))->toBe([true, false])
        ->and(json_decode($client->requests['orbit.events.node.updated']->body, true))->toBe($envelopes[1])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});

it('keeps a Rust notice whose broadcast failed and sends it, in order, on the next relay', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $notice = [
        'id' => 18, 'request_id' => '11111111-2222-4333-8444-666666666666', 'command' => 'vault:setup',
        'status' => 'running', 'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null,
        'duration_ms' => null, 'occurred_at' => '2026-01-01T00:00:00+00:00',
    ];
    $updated = [...$notice, 'status' => 'succeeded', 'duration_ms' => 10];
    foreach (['activity.created' => $notice, 'activity.updated' => $updated] as $type => $data) {
        DB::table('rust_firewall_notices')->insert([
            'type' => $type, 'fleet' => true, 'notice' => json_encode($data, JSON_THROW_ON_ERROR),
        ]);
    }
    DB::table('rust_firewall_notices')->insert(['type' => 'activity.created', 'fleet' => true, 'notice' => '{"id":']);

    $reverb = reverb_recorder(failing: true);
    app(RustFirewallNotices::class)->relay();

    // Both readable notices stay for Reverb; the unreadable one is dropped in the same pass.
    expect($reverb->sent)->toBe([])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(2);

    $reverb->failing = false;
    app(RustFirewallNotices::class)->relay();

    expect(array_column($reverb->sent, 'type'))->toBe(['activity.created', 'activity.updated'])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});

it('holds only the record of a Rust notice that cannot be built, and drops that notice after ten minutes', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder();
    $node = broadcast_node('unbuilt-notice', '10.44.0.3');
    $activity = [
        'id' => 19, 'request_id' => '11111111-2222-4333-8444-777777777777', 'command' => 'firewall:allow',
        'status' => 'running', 'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null,
        'duration_ms' => null, 'occurred_at' => '2026-01-01T00:00:00+00:00',
    ];
    // The Node snapshot without `primary_agent` throws while it is built; the Node's later notice waits behind it.
    $broken = DB::table('rust_firewall_notices')->insertGetId([
        'type' => 'node.updated', 'fleet' => true, 'notice' => json_encode(['id' => $node->id, 'assignments' => []], JSON_THROW_ON_ERROR),
    ]);
    DB::table('rust_firewall_notices')->insert([
        'type' => 'activity.created', 'fleet' => true, 'notice' => json_encode($activity, JSON_THROW_ON_ERROR),
    ]);
    DB::table('rust_firewall_notices')->insert([
        'type' => 'node.updated', 'fleet' => true,
        'notice' => json_encode(['id' => $node->id, 'primary_agent' => true, 'assignments' => []], JSON_THROW_ON_ERROR),
    ]);

    app(RustFirewallNotices::class)->relay();

    expect(array_column($reverb->sent, 'type'))->toBe(['activity.created'])
        ->and(DB::table('rust_firewall_notices')->pluck('type')->all())->toBe(['node.updated', 'node.updated']);

    $this->travel(11)->minutes();
    app(RustFirewallNotices::class)->relay();

    expect(array_column($reverb->sent, 'type'))->toBe(['activity.created', 'node.updated'])
        ->and(DB::table('rust_firewall_notices')->where('id', $broken)->exists())->toBeFalse()
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});

it('rests the relay for a while after the serving Reverb refused a broadcast', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder(failing: true);
    DB::table('rust_firewall_notices')->insert([
        'type' => 'activity.created', 'fleet' => true, 'notice' => json_encode([
            'id' => 20, 'request_id' => '11111111-2222-4333-8444-888888888888', 'command' => 'firewall:allow', 'status' => 'running',
            'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null, 'duration_ms' => null,
            'occurred_at' => '2026-01-01T00:00:00+00:00',
        ], JSON_THROW_ON_ERROR),
    ]);
    $relay = app(RustFirewallNotices::class);
    $relay->relay();
    $reverb->failing = false;
    // The same subscriber's next tick does not try again yet.
    $relay->relay();

    expect($reverb->sent)->toBe([])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(1);
});

it('keeps a released Task-cancel or router-unset pair whose broadcast failed, and sends it in order on the next relay', function (string $batch): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder(failing: true);
    $operation = Operation::query()->create([
        'kind' => 'cluster.router_unset', 'target_type' => 'cluster', 'target_id' => 3, 'status' => OperationStatus::Succeeded, 'input' => [],
    ]);
    $ids = [];
    foreach (['operation.created', 'operation.updated'] as $type) {
        $ids[] = DB::table('rust_firewall_notices')->insertGetId([
            'type' => $type, 'fleet' => true, 'notice' => json_encode(['id' => $operation->id], JSON_THROW_ON_ERROR),
        ]);
    }
    if ($batch === 'task-cancel') {
        $project = Project::query()->create([
            'name' => 'Relay', 'slug' => 'relay', 'repository_url' => 'https://github.com/orbit/relay.git', 'default_branch' => 'main',
        ]);
        $group = Task::query()->create([
            'project_id' => $project->id, 'title' => 'Cancelled group', 'brief' => 'Fixture', 'status' => TaskGroupStatus::Cancelled,
        ]);
        app(TaskBroadcasts::class)->flush();
        DB::table('rust_task_cancel_effects')->insert([
            'operation_id' => $operation->id, 'group_id' => $group->id, 'created_notice_id' => $ids[0], 'updated_notice_id' => $ids[1],
        ]);
        app()->instance(TaskExecutionLock::class, new class implements TaskExecutionLock
        {
            public function synchronized(int $groupId, Closure $operation, bool $wait = true): mixed
            {
                return $operation();
            }
        });
        app(RustTaskCancelEffects::class)->relay();
        expect(DB::table('rust_task_cancel_effects')->count())->toBe(0);
    } else {
        DB::table('rust_cluster_router_unset_notices')->insert([
            'operation_id' => $operation->id, 'cluster_id' => 3, 'created_notice_id' => $ids[0], 'updated_notice_id' => $ids[1],
        ]);
        app(RustRouterUnsetNotices::class)->relay();
        expect(DB::table('rust_cluster_router_unset_notices')->count())->toBe(0);
    }

    // The broadcast failed: both Operation notices stay for the relay instead of being lost.
    expect(array_filter($reverb->sent, static fn (array $sent): bool => str_starts_with($sent['type'], 'operation.')))->toBe([])
        ->and(DB::table('rust_firewall_notices')->whereIn('id', $ids)->count())->toBe(2);

    $reverb->failing = false;
    app(RustFirewallNotices::class)->relay();

    $sent = array_values(array_filter($reverb->sent, static fn (array $sent): bool => str_starts_with($sent['type'], 'operation.')));
    expect(array_column($sent, 'type'))->toBe(['operation.created', 'operation.updated', 'operation.updated'])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
})->with(['task-cancel', 'router-unset']);
it('keeps publishing later notices to the machine bus once each while Reverb refuses the head notice', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder(failing: true);
    $bus = NatsTestClient::install();
    foreach ([21, 22, 23] as $id) {
        DB::table('rust_firewall_notices')->insert([
            'type' => 'activity.created', 'fleet' => true, 'notice' => json_encode([
                'id' => $id, 'request_id' => "11111111-2222-4333-8444-0000000000{$id}", 'command' => 'firewall:allow', 'status' => 'running',
                'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null, 'duration_ms' => null,
                'occurred_at' => '2026-01-01T00:00:00+00:00',
            ], JSON_THROW_ON_ERROR),
        ]);
    }
    $relay = app(RustFirewallNotices::class);
    $relay->relay();
    $relay->relay();
    $relay->relay();

    // Reverb refused the head notice and rests; the bus still got every notice, in order, once.
    expect($reverb->sent)->toBe([])
        ->and($bus->published)->toBe(array_fill(0, 3, 'orbit.events.activity.created'))
        ->and(array_column(array_map(static fn (string $body): array => json_decode($body, true), [$bus->requests['orbit.events.activity.created']->body]), 'id'))->toBe([23])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(3);

    // Reverb is back once the rest is over: it gets all three in order, and the bus nothing again.
    $reverb->failing = false;
    (fn () => $this->resumeAt = 0.0)->call($relay);
    $relay->relay();

    expect(array_column($reverb->sent, 'id'))->toBe([21, 22, 23])
        ->and($bus->published)->toHaveCount(3)
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});

it('moves the machine bus past the first page during a long Reverb outage, once per notice and in order', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder(failing: true);
    $bus = NatsTestClient::install();
    foreach (range(1, 40) as $id) {
        DB::table('rust_firewall_notices')->insert(['type' => 'activity.created', 'fleet' => true, 'notice' => json_encode([
            'id' => 100 + $id, 'request_id' => sprintf('11111111-2222-4333-8444-%012d', $id), 'command' => 'firewall:allow',
            'status' => 'running', 'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null, 'duration_ms' => null,
            'occurred_at' => '2026-01-01T00:00:00+00:00',
        ], JSON_THROW_ON_ERROR)]);
    }
    $relay = app(RustFirewallNotices::class);
    foreach (range(1, 5) as $tick) {
        $relay->relay();
    }

    expect($reverb->sent)->toBe([])
        ->and($bus->published)->toHaveCount(40)
        ->and(DB::table('rust_firewall_notices')->count())->toBe(40);
});

it('keeps the bus cursor below a notice a batch still hides, so it reaches the bus once released during a Reverb outage', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    reverb_recorder(failing: true);
    $bus = NatsTestClient::install();
    $operation = Operation::query()->create([
        'kind' => 'cluster.router_unset', 'target_type' => 'cluster', 'target_id' => 3, 'status' => OperationStatus::Succeeded, 'input' => [],
    ]);
    $notice = static fn (int $id): array => ['type' => 'activity.created', 'fleet' => true, 'notice' => json_encode([
        'id' => $id, 'request_id' => sprintf('11111111-2222-4333-8444-%012d', $id), 'command' => 'firewall:allow', 'status' => 'running',
        'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null, 'duration_ms' => null, 'occurred_at' => '2026-01-01T00:00:00+00:00',
    ], JSON_THROW_ON_ERROR)];
    $hidden = DB::table('rust_firewall_notices')->insertGetId($notice(301));
    DB::table('rust_cluster_router_unset_notices')->insert([
        'operation_id' => $operation->id, 'cluster_id' => 3, 'created_notice_id' => $hidden, 'updated_notice_id' => $hidden,
    ]);
    foreach ([302, 303, 304] as $id) {
        DB::table('rust_firewall_notices')->insert($notice($id));
    }
    $relay = app(RustFirewallNotices::class);
    $relay->relay();
    $relay->relay();
    expect($bus->published)->toHaveCount(3);

    app(RustRouterUnsetNotices::class)->relay();
    $relay->relay();

    expect($bus->published)->toHaveCount(4)
        ->and(json_decode($bus->requests['orbit.events.activity.created']->body, true)['id'])->toBe(301);
});

it('relays both committed firewall Activity snapshots to Reverb with direct broadcast off', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_direct_broadcast' => false]);
    $reverb = reverb_recorder();
    $notice = [
        'id' => 17, 'request_id' => '11111111-2222-4333-8444-555555555555', 'command' => 'firewall:allow',
        'status' => 'running', 'caller_node_id' => 1, 'target_node_id' => null, 'error_code' => null,
        'duration_ms' => null, 'occurred_at' => '2026-01-01T00:00:00+00:00',
    ];
    $updated = [...$notice, 'status' => 'succeeded', 'target_node_id' => 2, 'duration_ms' => 10];
    $snapshots = [];
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$snapshots): void {
        $snapshots[] = $event->data;
    });
    foreach (['activity.created' => $notice, 'activity.updated' => $updated] as $type => $data) {
        DB::table('rust_firewall_notices')->insert([
            'type' => $type, 'fleet' => true, 'notice' => json_encode($data, JSON_THROW_ON_ERROR),
        ]);
    }

    $relay = app(RustFirewallNotices::class);
    $relay->relay();
    $relay->relay();

    expect(array_column($reverb->sent, 'type'))->toBe(['activity.created', 'activity.updated'])
        ->and(array_column($reverb->sent, 'channels'))->toBe([['private-orbit'], ['private-orbit']])
        ->and($snapshots)->toBe([$notice, $updated])
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});

it('stages PHP settlement of a Rust-owned Operation behind committed worker progress', function (): void {
    config(['orbit.rust_direct_broadcast' => true]);
    $reverb = reverb_recorder();
    $operation = new Operation([
        'kind' => 'analytics.update', 'target_type' => 'node', 'target_id' => 7,
        'status' => OperationStatus::Succeeded, 'sequence' => 3,
        'state' => ['engine' => ['owner' => 'rust']],
    ]);
    $operation->id = 41;
    $outbox = DB::table('rust_broadcast_outbox');
    $outbox->insert(['event' => 'operation.updated', 'channel' => 'operation.41',
        'snapshot' => json_encode([41, 'analytics.update', 'node', 7, 'running', 2, null], JSON_THROW_ON_ERROR)]);

    DB::beginTransaction();
    app(OperationBroadcaster::class)->changed($operation, true);
    DB::rollBack();
    expect($outbox->count())->toBe(1);

    app(OperationBroadcaster::class)->changed($operation, true);
    $rows = $outbox->orderBy('id')->get();
    expect($reverb->sent)->toBe([])
        ->and($rows->pluck('channel')->all())->toBe(['operation.41', 'operation.41', 'orbit'])
        ->and($rows->map(fn (object $row): mixed => json_decode($row->snapshot, true, flags: JSON_THROW_ON_ERROR)[5])->all())
        ->toBe([2, 3, 3]);
});
