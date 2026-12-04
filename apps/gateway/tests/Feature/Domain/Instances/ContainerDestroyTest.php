<?php

declare(strict_types=1);

use App\Actions\Instances\StartInstanceDestroyAction;
use App\Actions\Instances\StartInstanceUnregisterAction;
use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\ExpireOperationAction;
use App\Data\Operations\OperationData;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseStatements;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\ContainerDestroyExecutionCopies;
use App\Domain\Instances\ContainerModelRoute;
use App\Domain\Instances\DevelopmentInstanceCreateProjection;
use App\Domain\Instances\DevelopmentInstanceDestroyProjection;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceDestroyEngineFlow;
use App\Domain\Instances\InstanceLifecycleContributions;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceRemovalReaper;
use App\Domain\Instances\InstanceRemovalStatus;
use App\Domain\Instances\InstanceRemovalStep;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\NativeDevelopmentInstanceInput;
use App\Domain\Instances\RustInstanceDestroy;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Routes\RouteStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Models\Route;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Mockery\MockInterface;
use Orbit\Extensions\Conn\Domain\ConnInstanceLifecycle;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;
use Tests\Support\ReportedNodeReads;

uses(LazilyRefreshDatabase::class);
require_once __DIR__.'/ContainerInstanceHelpers.php';

beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
    $swamp = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'control', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit',
    ]));
    $swamp->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $this->socket = new class implements WebSocketClient
    {
        public array $messages = [];

        public array $values = [];

        public int $connects = 0;

        private array $last = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
        {
            $this->connects++;
        }

        public function send(array $message): void
        {
            $this->messages[] = $this->last = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            if ($this->last['type'] === 'workflow.run') {
                return [['id' => $this->last['id'], 'type' => 'event', 'event' => ['kind' => 'started',
                    'workflowName' => 'operation-instance-destroy', 'runId' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844']]];
            }
            $key = $this->last['payload']['key'] ?? '';
            if ($this->last['type'] === 'vault.put') {
                $this->values[$key] = $this->last['payload']['value'];
            }
            if ($this->last['type'] === 'vault.delete') {
                if (! array_key_exists($key, $this->values)) {
                    return [['id' => $this->last['id'], 'type' => 'error', 'error' => ['code' => 'not_found']]];
                }
                unset($this->values[$key]);
            }

            return [['id' => $this->last['id'], 'type' => $this->last['type'], 'payload' => ['data' => ['vaultName' => 'orbit-control-inputs',
                'secretKey' => $this->last['payload']['key'] ?? '', 'vaultType' => 'local_encryption']]]];
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    app()->instance(WebSocketClient::class, $this->socket);
    // The replication slot read of removal admission: no slot unless a test says otherwise.
    $this->slots = new class implements SshExecutor
    {
        public array $calls = [];

        public ?Closure $answer = null;

        public function execute(SshConnection $connection, RemoteCommand $command): CommandResult
        {
            $this->calls[] = [$connection, $command, stream_get_contents($command->protectedInput?->stream() ?? fopen('php://memory', 'r'))];

            return $this->answer === null ? new CommandResult(0, "orbit.slots\n", '', 1, false) : ($this->answer)($command);
        }
    };
    app()->instance(SshExecutor::class, $this->slots);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.run_token' => 'test-token']);
});

function destroyDefault(): Instance
{
    $create = containerCreate(containerDefaultProject(), containerDefaultNode());
    $create->forceFill(['status' => 'succeeded', 'finished_at' => now()])->save();
    $default = Instance::query()->findOrFail($create->target_id);
    $default->update(['status' => InstanceState::Active, 'first_setup_pending' => false, 'branch' => 'main', 'starting_commit' => str_repeat('c', 40)]);
    $default->runtime()->get()->each->update(['seed_commit' => str_repeat('c', 40), 'power_state' => InstanceRuntimePowerState::Running]);

    return $default->refresh();
}

function destroyClone(Instance $default, bool $migrated = false): Instance
{
    $clone = Instance::query()->create(['project_id' => $default->project_id, 'node_id' => $default->node_id, 'name' => 'feature',
        'status' => InstanceState::Active, 'branch' => 'feature', 'starting_commit' => str_repeat('c', 40), 'source_layout' => 'checkout', 'checkout_path' => '/tmp/reservation', 'first_setup_pending' => false]);
    $clone->update(['checkout_path' => InstanceContainer::workspaceOnNode($clone)]);
    app(InstanceContainer::class)->reserve($clone, $default->node, $migrated ? null : $default);

    return $clone->refresh();
}

function destroyTerminal(Operation $operation, string $status, array $result = []): array
{
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'destroy-run'], 'finished_at' => null])->save();

    return ['status' => $status, 'run_id' => 'destroy-run', 'result' => $result, 'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String()];
}

function signedDestroy(Instance $clone): Operation
{
    $clone->node->accessibleNodes()->syncWithoutDetaching([$clone->node_id]);
    $id = test()->withServerVariables(['REMOTE_ADDR' => $clone->node->wireguard_ip])
        ->deleteJson('/api/v1/instances/'.$clone->id, ['force' => true])->assertAccepted()->json('data.id');

    return Operation::query()->findOrFail($id);
}

/** The catalogue primitives the container's removal composes, and the features it needs of them. */
const DestroyActions = ['incus.instance.read', 'incus.instance.ensure', 'incus.device.ensure', 'incus.volume.list', 'incus.volume.ensure', 'incus.acl.ensure',
    'ufw.rule.list', 'ufw.ensure_rule', 'discard', 'file.ensure'];

const DestroyFeatures = ['incus.instance.read_expanded', 'incus.instance.stop_frozen', 'incus.device.ensure_fenced', 'incus.volume.ensure_fenced',
    'incus.volume.absent_snapshots', 'incus.acl.ensure_fenced', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'discard.fenced', 'discard.legacy'];

/** The removal's steps without a Route, in order: the lists and their checks before the first change; the slots for disks, spares and rules are bound and skipped when not needed. */
const DestroyRemovalSteps = ['read', 'check', 'rules', 'ruleplan', 'stop', 'guard', 'detach-0', 'detach-1', 'detach-2', 'detach-3', 'delete', 'acl', 'relist',
    'verify', 'rule-0', 'rule-1', 'rule-2', 'rule-3', 'rule-4', 'rule-5', 'rule-6', 'rule-7', 'rule-8', 'rule-9', 'rule-10', 'rule-11', 'rule-12', 'rule-13',
    'rule-14', 'rule-15', 'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base', 'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'];

/** The KV entry of a Node that takes the removal. */
function destroyNodeEntry(array $actions = DestroyActions): Payload
{
    return new Payload(json_encode(['actions' => $actions, 'features' => DestroyFeatures], JSON_THROW_ON_ERROR));
}

/** The read of a running container on the admitted pool, as the expanded `incus.instance.read` answers it. */
function destroyRead(array $more = []): string
{
    return json_encode(['state' => 'present', 'status' => 'Running', 'config' => [], 'snapshots' => [], 'type' => 'container', 'ephemeral' => false,
        'disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance']], ...$more], JSON_THROW_ON_ERROR);
}

/**
 * Answers every published order of the container's removal with its primitive's success, or the line `$lines` names for its step,
 * until no order is outstanding.
 *
 * @param  array<string, array<string, mixed>>  $lines
 * @return list<string> the steps it answered, in order
 */
function destroyAnswer(Engine $engine, Operation $operation, array $lines = []): array
{
    $answered = [];
    for ($round = 0; $round < 40; $round++) {
        // A sent step's order goes out with the run's next event.
        $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->where('status', 'sent')->where('node_id', '>', 0)
            ->whereNotNull('first_order_expires_ms')->orderBy('id')->get();
        if ($steps->isEmpty()) {
            return $answered;
        }
        foreach ($steps as $step) {
            $answer = $lines[$step->name] ?? match ($step->action) {
                'incus.instance.read' => ['status' => 'output', 'stdout' => destroyRead()],
                'incus.volume.list' => ['status' => 'output', 'stdout' => '{"volumes":[]}'],
                'ufw.rule.list' => ['status' => 'output', 'stdout' => '{"rules":[]}'],
                'discard' => ['status' => 'done'],
                default => ['status' => 'applied', 'changes' => 1],
            };
            $answered[] = $step->name;
            $engine->onReceipt(['node' => $step->node_id, 'line' => ['operation' => $operation->id.':'.$step->name, 'action' => $step->action,
                'target' => $step->target, ...$answer]]);
        }
    }

    return $answered;
}

function configureDestroyEngine(): void
{
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.engine.kinds' => ['instance.destroy'], 'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair))]);
    // A read of a Node's report on a connection of its own answers what the test's bus reports.
    app()->instance(NodeReadBus::class, new ReportedNodeReads);
}

function destroyBus(): MockInterface
{
    configureDestroyEngine();

    return test()->mock(MachineBus::class);
}

function destroyOrderBus(Closure $dispatch, ?Closure $subscribe = null): void
{
    configureDestroyEngine();
    $client = new class($dispatch, $subscribe) extends Client
    {
        public function __construct(private readonly Closure $respond, private readonly ?Closure $subscribe)
        {
            parent::__construct();
        }

        public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
        {
            return ($this->respond)($name, $payload);
        }

        public function ping(): bool
        {
            return true;
        }

        public function subscribeRequests(bool $force = false): void
        {
            $this->subscribe?->__invoke();
        }
    };
    app()->instance(MachineBus::class, new EngineBus(static fn (): Client => $client));
}

it('holds the signed removal and the Instance lock until the executor repeats its terminal receipt', function (): void {
    $default = destroyDefault();
    $clone = destroyClone($default);
    $savedRuntime = $clone->runtime()->firstOrFail();
    $operation = null;
    $sent = [];
    $recordedExpiries = [];
    $subjects = [];
    destroyOrderBus(function (string $subject, mixed $payload) use ($clone, &$operation, &$sent, &$recordedExpiries, &$subjects): object {
        $subjects[] = $subject;
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry();
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            return (object) [];
        }
        if ($subject === 'orbit.engine.start') {
            throw new RuntimeException('start acknowledgement lost');
        }
        if ($subject === "orbit.node.{$clone->node_id}.orders" && $payload instanceof Payload) {
            $order = json_decode((string) base64_decode(explode('.', $payload->body)[0], true), true, flags: JSON_THROW_ON_ERROR);
            $recordedExpiries[] = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail()->first_order_expires_ms;
            $sent[] = $order;
            if (count($sent) === 1) {
                throw new RuntimeException('order publish acknowledgement lost');
            }
        }

        return new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    $lock = OperationStore::lockKey('instance', $clone->id);
    app(StartSwampRun::class)->start($operation);
    $operation->refresh();
    expect($operation->state['swamp_run_id'])->toBe(EngineRun::runIdOf($operation->id))
        ->and($operation->lock_key)->toBe($lock)->and($clone->refresh()->status)->toBe(InstanceState::Removing);
    $engine = app(Engine::class);
    $engine->nudgeIfStalled($operation);
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect(array_slice($subjects, -3))->toBe(["orbit.engine.schedule.{$operation->id}.read.1",
        '$JS.API.CONSUMER.CREATE.ORDERS.node-'.$clone->node_id, "orbit.node.{$clone->node_id}.orders"]);
    expect($sent)->toHaveCount(1)
        ->and($sent[0])->toMatchArray(['action' => 'incus.instance.read', 'target' => (string) $clone->node_id, 'operation' => $operation->id.':read',
            'input' => ['project' => $savedRuntime->incus_project, 'name' => $savedRuntime->container_name, 'timeout_seconds' => 30, 'expanded' => true]]);

    $this->travel(601)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect($sent)->toHaveCount(2)->and($sent[1]['nonce'])->not->toBe($sent[0]['nonce'])
        ->and(array_slice($recordedExpiries, 0, 2))->toBe([$sent[0]['expires_ms'], $sent[0]['expires_ms']])
        ->and($sent[1]['input'])->toBe($sent[0]['input'])->and($sent[1]['operation'])->toBe($sent[0]['operation']);
    $line = ['action' => 'incus.instance.read', 'target' => (string) $clone->node_id, 'operation' => $operation->id.':read'];
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'refused', 'reason' => 'action_not_enabled']]);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'failed', 'code' => 'executor.order_expired']]);
    $engine->onReceipt(['node' => $clone->node_id + 1, 'line' => [...$line, 'status' => 'output', 'stdout' => destroyRead()]]);
    $replay = ['status' => 'refused', 'reason' => 'replayed_nonce', 'operation' => $line['operation']];
    foreach (['operation' => ($operation->id + 1).':read', 'target' => (string) $default->id, 'action' => 'instance.stop'] as $field => $wrong) {
        $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$replay, 'first' => [...$line, 'status' => 'output', 'stdout' => destroyRead(), $field => $wrong]]]);
    }
    expect($operation->refresh()->status)->toBe(OperationStatus::Running)->and($operation->lock_key)->toBe($lock)
        ->and($clone->runtime()->exists())->toBeTrue()
        ->and(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($clone, true)))->toBe('operation.target_busy');

    // Every primitive of the removal answers once; a repeated receipt of a finished step only counts as late.
    $answered = destroyAnswer($engine, $operation);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'output', 'stdout' => destroyRead()]]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)->and($operation->lock_key)->toBeNull()
        ->and($answered)->toBe(['read', 'rules', 'stop', 'delete', 'acl', 'relist', 'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base',
            'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'])
        ->and(array_values(array_unique(array_column($sent, 'action'))))->toBe(['incus.instance.read', 'ufw.rule.list', 'incus.instance.ensure', 'incus.acl.ensure',
            'incus.volume.list', 'discard', 'file.ensure'])
        ->and($operation->result)->toBe(['removed' => true])->and($clone->fresh())->toBeNull()->and($default->runtime()->exists())->toBeTrue()
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->status)->toBe(InstanceRemovalStatus::Completed)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail()->late)->toBe(1)
        ->and(array_column($this->socket->messages, 'type'))->not->toContain('workflow.run');
});

it('cancels signed removal that never reached publication', function (string $point): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->once()->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'nudge')->once();
    $bus->shouldNotReceive('publishOrder');
    $operation = signedDestroy($clone);
    $engine = app(Engine::class);
    app(StartSwampRun::class)->start($operation);
    $key = config('orbit.executor.signing_key');
    if ($point === 'signer unavailable') {
        config(['orbit.executor.signing_key' => null]);
        $bus->shouldNotReceive('scheduleDeadline');
    } else {
        $bus->shouldReceive('scheduleDeadline')->once()->andThrow(new RuntimeException('deadline not published'));
    }
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    config(['orbit.executor.signing_key' => $key]);
    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail();
    expect($step->first_sent_ms)->not->toBeNull()->and($step->first_order_expires_ms)->toBeNull()
        ->and($operation->refresh()->lock_key)->not->toBeNull();
    if ($operation->cancel_requested_at === null) {
        $engine->onReceipt(['node' => $clone->node_id, 'line' => ['operation' => $operation->id.':remove',
            'action' => 'instance.destroy', 'target' => (string) $clone->id, 'status' => 'done']]);
        expect($operation->refresh()->status)->toBe(OperationStatus::Running);
        app(CancelOperationAction::class)->execute($operation);
    }
    $this->travel(16)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)->and($operation->lock_key)->toBeNull()
        ->and($clone->runtime()->exists())->toBeTrue()->and($step->refresh()->sends)->toBe(1);
})->with(['signer unavailable', 'deadline unavailable']);

it('cancels before the signed order is handed to NATS', function (string $point): void {
    $clone = destroyClone(destroyDefault());
    $operation = null;
    $subjects = [];
    $consumerExpiries = [];
    destroyOrderBus(function (string $subject) use ($point, &$operation, &$subjects, &$consumerExpiries): object {
        $subjects[] = $subject;
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry();
        }
        if (str_starts_with($subject, 'orbit.engine.schedule.') && $point === 'cancel while scheduling the deadline') {
            app(CancelOperationAction::class)->execute($operation);
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            $consumerExpiries[] = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail()->first_order_expires_ms;
            if ($point === 'consumer setup failed') {
                throw new RuntimeException('consumer setup failed');
            }
            if ($point === 'cancel during consumer setup') {
                app(CancelOperationAction::class)->execute($operation);
            }

            return (object) [];
        }

        return new Payload('{"seq":1}');
    }, function () use ($point, &$operation): void {
        if ($point === 'cancel during reply subscription setup') {
            app(CancelOperationAction::class)->execute($operation);
        }
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail();
    expect($consumerExpiries)->toBe([null])->and($step->first_order_expires_ms)->toBeNull()
        ->and($operation->refresh()->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id));
    if ($point === 'consumer setup failed') {
        app(CancelOperationAction::class)->execute($operation);
    }
    $this->travel(16)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($subjects)->not->toContain("orbit.node.{$clone->node_id}.orders")
        ->and($operation->refresh()->status)->toBe(OperationStatus::Cancelled)->and($operation->lock_key)->toBeNull()
        ->and($step->refresh()->sends)->toBe(1)->and($clone->runtime()->exists())->toBeTrue();
})->with(['consumer setup failed', 'cancel during consumer setup', 'cancel during reply subscription setup', 'cancel while scheduling the deadline']);

it('starts the entire Swamp destroy if its admitted plan or executor is outside the slice', function (string $case): void {
    $clone = destroyClone(destroyDefault(), migrated: $case === 'not a clone');
    if ($case === 'process') {
        Process::query()->create(['node_id' => $clone->node_id, 'name' => 'worker', 'owner_type' => Instance::MorphAlias, 'owner_id' => $clone->id,
            'runtime' => 'systemd', 'runtime_config' => ['command' => ['node', 'worker.js']], 'status' => 'active']);
    }
    $bus = destroyBus();
    if ($case === 'missing ufw.rule.list') {
        $bus->shouldReceive('nodeActions')->with($clone->node_id)->once()->andReturn(array_values(array_diff(DestroyActions, ['ufw.rule.list'])));
        $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    } else {
        $bus->shouldReceive('nodeActions')->with($clone->node_id)->times($case === 'not advertised' ? 1 : 0)->andReturn(['instance.stop']);
    }
    $bus->shouldNotReceive('publishStart', 'publishOrder');
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $run = array_values(array_filter($this->socket->messages, static fn (array $message): bool => $message['type'] === 'workflow.run'));
    expect($run)->toHaveCount(1)->and($run[0]['payload']['workflowIdOrName'])->toBe('operation-instance-destroy')
        ->and(Engine::owns($operation->refresh()))->toBeFalse()
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->exists())->toBeFalse();
})->with(['not a clone', 'process', 'not advertised', 'missing ufw.rule.list']);

it('does not select signed removal for other admitted obligations or altered ownership', function (string $path, mixed $value): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldNotReceive('nodeActions');
    $operation = signedDestroy($clone);
    $input = $operation->input;
    data_set($input, $path, $value);
    $operation->input = $input;

    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
})->with([
    'route' => ['members.0.route_id', 42],
    'secondary route' => ['additional_route_ids', [42]],
    'server, including Valkey' => ['direct_destroy.database.servers', [['server_id' => 8]]],
    'SQLite' => ['direct_destroy.database.sqlite', [['id' => 8]]],
    'custom teardown' => ['direct_destroy.teardown', [['id' => 8]]],
    'pending create or completion' => ['after_operation_id', 8],
    'CI hold' => ['container_destroy.ci_hold', true],
    'default' => ['name', 'default'],
    'unforced' => ['force', false],
    'different owned volume' => ['container_destroy.inner_volume', 'inner-987654'],
]);

it('stops resending before an order could outlive the journal and projects a late terminal refusal', function (int $offset, int $attempts): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->once()->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart')->once();
    $bus->shouldReceive('nudge');
    $bus->shouldReceive('scheduleDeadline')->times($attempts);
    $expiries = [];
    $bus->shouldReceive('publishOrder')->times($attempts)->andReturnUsing(function (int $node, SignedExecutorOrder $order, Closure $claim) use (&$expiries): void {
        if ($claim()) {
            $expiries[] = $order->expiresMs;
        }
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $firstExpiry = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail()->first_order_expires_ms;
    $horizon = $firstExpiry - ExecutorOrderSigner::MaxExpiryAheadMs + ExecutorJournalLookup::RetentionMs;
    $this->travelTo(Carbon::createFromTimestampMs($horizon - ExecutorOrderSigner::StepExpiresAfterMs + $offset));
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect($expiries)->toBe($attempts === 2 ? [$firstExpiry, $horizon] : [$firstExpiry]);
    $this->travelTo(Carbon::createFromTimestampMs($horizon + 60_000));
    app(CancelOperationAction::class)->execute($operation);
    app(ExpireOperationAction::class)->execute($operation->refresh());
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $engine->nudgeIfStalled($operation->refresh());
    $line = ['operation' => $operation->id.':read', 'action' => 'incus.instance.read', 'target' => (string) $clone->node_id];
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'refused', 'reason' => 'expired']]);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'failed', 'code' => 'executor.order_expired']]);

    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail();
    expect($step->resend_at_ms)->toBeNull()->and($step->sends)->toBe($attempts)
        ->and($operation->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id))
        ->and(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($clone, true)))->toBe('operation.target_busy');
    $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, 'status' => 'refused', 'reason' => 'replayed_nonce',
        'first' => [...$line, 'status' => 'failed', 'code' => 'incus.api_failed']]]);
    $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
        ->and($operation->error_code)->toBe('instance.removal_incomplete')->and($operation->failed_step)->toBe('Delete the container')
        ->and($removal->status)->toBe(InstanceRemovalStatus::Failed)->and($removal->failed_step)->toBe(InstanceRemovalStep::RuntimeCleanup)
        // main's `instance.removal_incomplete`: the reaper retries it.
        ->and(InstanceRemovalReaper::stuck($removal))->toBeFalse()
        ->and($clone->refresh()->status)->toBe(InstanceState::Removing)->and($clone->runtime()->exists())->toBeTrue();
})->with(['last valid expiry' => [0, 2], 'expiry would cross the horizon' => [1, 1], 'journal can have compacted' => [60_000, 1]]);

it('records bounded redacted signed removal diagnostics in the public Operation', function (string $code, string $label, bool $omitted = false): void {
    $clone = destroyClone(destroyDefault());
    $clone->environmentValues()->create(['env_key' => 'CUSTOM_VALUE', 'env_value' => 'disposable-env-sentinel']);
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->once()->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'scheduleDeadline')->once();
    $bus->shouldReceive('publishOrder')->once()->andReturnUsing(static fn (int $node, SignedExecutorOrder $order, Closure $claim): bool => $claim());
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $detail = $omitted ? 'The incomplete native diagnostic line was omitted.' : str_repeat("Ressource occupée\n", 500)
        .'Error: could not clean disposable-env-sentinel at https://user:disposable-url-sentinel@example.test/owned';
    $engine->onReceipt(['node' => $clone->node_id, 'line' => ['operation' => $operation->id.':read', 'action' => 'incus.instance.read',
        'target' => (string) $clone->node_id, 'status' => 'failed', 'code' => $code, 'detail' => $detail]]);

    $error = OperationData::fromModel($operation->refresh())->error;
    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->firstOrFail();
    expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->failed_step)->toBe($label)
        ->and($error['stderr_recorded'])->toBeTrue()->and($error['detail'])->toBe($step->error_detail)
        ->and(strlen($error['detail']))->toBeLessThanOrEqual(4096)->and(mb_check_encoding($error['detail'], 'UTF-8'))->toBeTrue()
        ->and($error['detail'])->toContain($omitted ? $detail : 'Error: could not clean [REDACTED] at https://[REDACTED]@example.test/owned')
        ->not->toContain('disposable-env-sentinel', 'disposable-url-sentinel');
})->with([
    'incus' => ['incus.api_failed', 'Delete the container'],
    'deadline' => ['incus.operation_timeout', 'Delete the container'],
    'recorded but omitted' => ['incus.api_failed', 'Delete the container', true],
]);

it('does not bind or dispatch signed removal while another Operation holds the Instance lock', function (): void {
    $clone = destroyClone(destroyDefault());
    $lock = OperationStore::lockKey('instance', $clone->id);
    $other = Operation::query()->create(['kind' => 'instance.sleep', 'target_type' => 'instance', 'target_id' => $clone->id,
        'node_id' => $clone->node_id, 'status' => OperationStatus::Running, 'lock_key' => $lock, 'input' => [], 'state' => []]);
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->once()->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldNotReceive('publishStart', 'publishOrder');
    $operation = signedDestroy($clone);

    expect(containerRefusal(fn () => app(StartSwampRun::class)->start($operation)))->toBe('operation.target_busy')
        ->and($other->refresh()->lock_key)->toBe($lock)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->state)->not->toHaveKey('swamp_run_id')
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->status)->toBe(InstanceRemovalStatus::Failed)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->exists())->toBeFalse();
});

it('keeps container default destruction unavailable in this clone-only slice', function (bool $force): void {
    $default = destroyDefault();
    $before = Operation::query()->count();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($default, $force)))->toBe('operation.kind_unavailable')
        ->and(Operation::query()->count())->toBe($before)->and($default->fresh()->status)->toBe(InstanceState::Active);
})->with([false, true]);

it('removes a container default only on the operator list and without a copy, with or without an inner volume', function (string $case, string $code, bool $inner): void {
    $default = destroyDefault();
    // A trial default of a nested fleet, made with an inner volume or before it (docs/reference/development-containers.md#destroy).
    $default->runtime()->update(['inner_volume' => $inner ? 'inner-'.$default->id : null]);
    config(['instances.default_destroy_projects' => match ($case) {
        'Project not listed' => [$default->project_id + 1],
        'malformed list' => ['0' => 'x'],
        default => [$default->project_id],
    }]);
    if ($case === 'a copy exists') {
        destroyClone($default);
    }
    $before = Operation::query()->count();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($default->refresh(), $case !== 'no --force')))->toBe($code)
        ->and(Operation::query()->count())->toBe($before)->and($default->fresh()->status)->toBe(InstanceState::Active);
})->with([
    'Project not listed' => ['Project not listed', 'operation.kind_unavailable'],
    'malformed list' => ['malformed list', 'instance.default_destroy_projects_invalid'],
    'a copy exists' => ['a copy exists', 'instance.default_has_copies'],
    'no --force' => ['no --force', 'instance.container_destroy_force_required'],
])->with(['inner volume' => true, 'no inner volume' => false]);

it('keeps a listed nested-fleet default without an inner volume refused while a copy of it exists', function (): void {
    // The shape of the first nested-fleet default: the nested Incus project, no inner volume, and task copies of it.
    $default = destroyDefault();
    // The database keeps a recorded project from changing, so the runtime row is made again with the nested project.
    $row = $default->runtime()->firstOrFail()->getAttributes();
    $default->runtime()->delete();
    unset($row['id']);
    InstanceRuntime::query()->create([...$row, 'incus_project' => InstancePlacement::NestedProject, 'inner_volume' => null, 'idmap_size' => 101000000]);
    config(['instances.default_destroy_projects' => [$default->project_id]]);
    $copy = destroyClone($default->refresh());
    $before = Operation::query()->count();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($default->refresh(), true)))->toBe('instance.default_has_copies')
        ->and(Operation::query()->count())->toBe($before)->and($default->fresh()->status)->toBe(InstanceState::Active)
        ->and($copy->fresh()->status)->toBe(InstanceState::Active)->and($copy->runtime()->value('incus_project'))->toBe(InstancePlacement::NestedProject);
});

it('destroys a listed container default without a copy and frees its records', function (bool $inner): void {
    $default = destroyDefault();
    // A trial default is stopped; the removal does not start it first.
    $default->runtime()->update(['inner_volume' => $inner ? 'inner-'.$default->id : null, 'power_state' => InstanceRuntimePowerState::Stopped]);
    config(['instances.default_destroy_projects' => [$default->project_id]]);

    $operation = app(StartInstanceDestroyAction::class)->execute($default->refresh(), true);
    expect($operation->input['container_destroy'])->toMatchArray(['name' => 'instance-'.$default->id]);
    // Only a default with an inner volume names one, so the run deletes no volume for the other.
    $inner
        ? expect($operation->input['container_destroy']['inner_volume'])->toBe('inner-'.$default->id)
        : expect($operation->input['container_destroy'])->not->toHaveKey('inner_volume');
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'succeeded'));
    expect($default->fresh())->toBeNull()
        ->and(InstanceRuntime::query()->where('instance_id', $default->id)->exists())->toBeFalse();
})->with(['inner volume' => true, 'no inner volume' => false]);

it('destroys an unlisted container default whose create failed and is retained for a retry', function (InstanceState $state): void {
    $default = destroyDefault();
    $default->update(['status' => $state, 'failed_step' => 'container', 'error_code' => 'instance.container_endpoint_unresolved']);
    config(['instances.default_destroy_projects' => []]);
    // The failed create has ended and let go of the Instance.
    Operation::query()->where('lock_key', OperationStore::lockKey('instance', $default->id))->update(['lock_key' => null]);

    $operation = app(StartInstanceDestroyAction::class)->execute($default->refresh(), true);
    expect($operation->input['container_destroy'])->toMatchArray(['name' => 'instance-'.$default->id, 'acl' => 'instance-'.$default->id])
        ->and($default->fresh()->status)->toBe(InstanceState::Removing);
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'succeeded'));
    expect($default->fresh())->toBeNull()
        ->and(InstanceRuntime::query()->where('instance_id', $default->id)->exists())->toBeFalse();
})->with(['reserved' => InstanceState::Reserved, 'source resolved' => InstanceState::SourceResolved]);

it('keeps an unlisted container default refused while a create holds it, also an expired retry whose run is unsettled', function (InstanceState $state, bool $expired): void {
    $default = destroyDefault();
    config(['instances.default_destroy_projects' => []]);
    $default->update(['status' => $state, 'failed_step' => 'container', 'error_code' => 'instance.create_container_failed']);
    // The default's own create has ended and let go of the Instance; its retry now holds it.
    Operation::query()->where('lock_key', OperationStore::lockKey('instance', $default->id))->update(['lock_key' => null]);
    $retry = containerCreate($default->project, $default->node);
    $retry->forceFill(['status' => OperationStatus::Running, 'attempts' => 1, 'started_at' => now(), 'state' => [...($retry->state ?? []), 'swamp_run_id' => 'retry-run']])->save();
    expect($retry->target_id)->toBe($default->id)->and($retry->lock_key)->toBe(OperationStore::lockKey('instance', $default->id));
    if ($expired) {
        // The Gateway times the retry out while its run may still go: it keeps the Instance lock until the run settles.
        $this->travel(OperationRunBudgets::seconds($retry) + 60)->seconds();
        app(ExpireOperationAction::class)->execute($retry->refresh());
        expect(ExpireOperationAction::expiredUnsettled($retry->refresh()))->toBeTrue()
            ->and($retry->lock_key)->toBe(OperationStore::lockKey('instance', $default->id));
    }
    $before = Operation::query()->count();
    $cancel = $retry->refresh()->cancel_requested_at?->toIso8601String();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($default->refresh(), true)))->toBe('operation.kind_unavailable')
        ->and(Operation::query()->count())->toBe($before)->and($default->fresh()->status)->toBe($state)
        ->and($retry->refresh()->status)->toBe($expired ? OperationStatus::Failed : OperationStatus::Running)->and($retry->cancel_requested_at?->toIso8601String())->toBe($cancel)
        ->and($retry->lock_key)->toBe(OperationStore::lockKey('instance', $default->id));
})->with(['reserved' => InstanceState::Reserved, 'source resolved' => InstanceState::SourceResolved])
    ->with(['running retry' => false, 'expired unsettled retry' => true]);

it('requires force for non-default cleanup until guarded removal is built', function (bool $migrated): void {
    $clone = destroyClone(destroyDefault(), $migrated);
    $before = Operation::query()->count();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($clone, false)))->toBe('instance.container_destroy_force_required')
        ->and(Operation::query()->count())->toBe($before)->and($clone->fresh()->status)->toBe(InstanceState::Active);
})->with(['clone' => false, 'migrated checkout' => true]);

it('removes container Processes and disabled Conn records and frees the port only after success', function (bool $migrated): void {
    $default = destroyDefault();
    $clone = destroyClone($default, $migrated);
    $port = $clone->runtime->t3_port;
    $process = Process::query()->forceCreate(['owner_type' => 'instance', 'owner_id' => $clone->id, 'name' => 'worker', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['node', 'worker.js']], 'status' => 'active']);
    $environment = ConnEnvironment::query()->forceCreate(['instance_id' => $clone->id, 'environment_id' => 'clone-env', 'label' => 'clone',
        'url' => 'http://10.44.0.7:3800', 'node_id' => $clone->node_id, 'admin_session' => 'gateway-private-value',
        'admin_session_expires_at' => now()->addDay(), 'registered_at' => now()]);
    $pairing = ConnPairing::query()->create(['node_id' => $clone->node_id, 'conn_environment_id' => $environment->id, 'client_label' => 'mac', 'credential' => 'private-link']);
    $create = Operation::query()->create(['kind' => $migrated ? 'instance.migrate' : 'instance.create', 'target_type' => 'instance', 'target_id' => $clone->id,
        'node_id' => $clone->node_id, 'status' => 'succeeded', 'input' => [], 'state' => [],
        'result' => ['t3' => ['gateway_session' => ['vault' => 'orbit-control-inputs', 'key' => 'native-gateway-copy']]]]);
    app(ExtensionStore::class)->set('conn', false);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    expect($operation->input['direct_destroy']['runtime']['processes'][0]['process_id'])->toBe($process->id)
        ->and($clone->runtime()->value('t3_port'))->toBe($port);
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'succeeded'));
    expect($clone->fresh())->toBeNull()->and($process->fresh())->toBeNull()->and($environment->fresh())->toBeNull()->and($pairing->fresh())->toBeNull()
        ->and($default->fresh()->status)->toBe(InstanceState::Active);
    expect(InstanceRuntime::query()->where('node_id', $clone->node_id)->where('t3_port', $port)->exists())->toBeFalse();
    // The freed port is not given again at once: the next clone takes the port after it (development-containers.md#prepare-a-node).
    $next = destroyClone($default);
    expect($next->runtime->t3_port)->toBe($port + 1);
    expect($default->runtime()->exists())->toBeTrue();
    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key')->all();
    expect($deleted)->toContain('native-gateway-copy', ($migrated ? 'instance-migrate-model-' : 'instance-create-model-').$create->id)
        ->toContain(($migrated ? 'instance-migrate-processes-' : 'instance-create-processes-').$create->id)
        ->not->toContain('instance-create-model-'.Operation::query()->where('target_id', $default->id)->value('id'));
})->with(['clone' => false, 'migrated checkout' => true]);

it('deletes the clone stdin and stage copies of a create, also a failed or cancelled one that keeps its Instance, at its destroy', function (string $status): void {
    $default = destroyDefault();
    $clone = destroyClone($default);
    // A failed or cancelled create keeps its reserved Instance (retained_for_retry); its execution copies stay until this destroy.
    $create = Operation::query()->create(['kind' => 'instance.create', 'target_type' => 'instance', 'target_id' => $clone->id,
        'node_id' => $clone->node_id, 'status' => $status, 'input' => [], 'state' => []]);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'succeeded'));

    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key')->all();
    expect($clone->fresh())->toBeNull()
        ->and($deleted)->toContain('instance-create-clone-'.$create->id, 'instance-create-stage-'.$create->id, 'instance-create-launch-'.$create->id, 'instance-create-redact-token-'.$create->id, 'instance-create-redact-model-'.$create->id, 'instance-git-credential-'.$create->id, 'instance-create-model-'.$create->id);
})->with(['failed', 'cancelled', 'succeeded']);

it('keeps retained Git findable in the destroy result after deleting a migrated Instance', function (): void {
    $clone = destroyClone(destroyDefault(), true);
    $path = '/home/orbit/apps/tool/feature.orbit-retired-git';
    $at = '2026-11-10T19:00:00+00:00';
    $clone->update(['retained_git_path' => $path, 'retained_git_at' => $at]);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $terminal = destroyTerminal($operation, 'succeeded');

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, $terminal);

    expect($clone->fresh())->toBeNull()
        ->and(OperationData::summary($operation->fresh())->result)->toBe([
            'removed' => true, 'retained_git_path' => $path, 'retained_git_at' => $at,
        ]);
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation->fresh(), $terminal);
    expect($operation->fresh()->result)->toBe([
        'removed' => true, 'retained_git_path' => $path, 'retained_git_at' => $at,
    ]);
});

it('keeps a failed removal retryable without freeing the port', function (): void {
    $default = destroyDefault();
    $clone = destroyClone($default);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $failure = ['summary' => ['failed_steps' => ['Delete the container']], 'steps' => ['Delete the container' => ['exit_code' => 1]]];
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'failed', $failure));
    expect($operation->fresh()->error_code)->toBe('instance.removal_incomplete')->and($clone->fresh()->status)->toBe(InstanceState::Removing)
        ->and($clone->runtime()->exists())->toBeTrue();
    $retry = app(StartInstanceDestroyAction::class)->execute($clone->fresh(), true);
    expect($retry->input['removal_id'])->toBe($operation->input['removal_id'])->and($retry->input['force'])->toBeTrue();
    app(DevelopmentInstanceDestroyProjection::class)->apply($retry, destroyTerminal($retry, 'succeeded'));
    expect($clone->fresh())->toBeNull();
});

it('names the refusal of an owned database server child by the child\'s own code', function (string $dropOut, int $dropExit, string $code, string $step): void {
    $clone = destroyClone(destroyDefault());
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    // The drop exits 1 on a refusal, which the child allows, so the end check is the step that fails.
    $failure = ['summary' => ['failed_steps' => ['Check they are gone', 'Drop owned databases-0']],
        'steps' => ['Drop databases and users' => ['status' => 'succeeded', 'stdout' => $dropOut, 'exit_code' => $dropExit],
            'Check they are gone' => ['status' => 'failed', 'exit_code' => 1], 'Drop owned databases-0' => ['status' => 'failed']]];
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'failed', $failure));
    expect($operation->fresh()->error_code)->toBe($code)->and($operation->fresh()->result['failed_step'] ?? null)->toBe($step)
        ->and($clone->fresh()->status)->toBe(InstanceState::Removing);
})->with([
    'a session blocks the drop' => ["database.in_use\n", 1, 'database.in_use', 'Drop databases and users'],
    'the drop batch fails' => ['', 1, 'database.server_admin_failed', 'Drop databases and users'],
    'a name remains' => ['', 0, 'database.destroy_incomplete', 'Check they are gone'],
]);

it('records the failed container deletion\'s stderr tail from the removal file, redacted and bounded, as recorded stderr', function (): void {
    $clone = destroyClone(destroyDefault());
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    // Swamp keeps no stderr of a failed command step; the phase writes its failed task and stderr tail into remove.json.
    $line = 'Stop and delete the container with its snapshots and volume: non-zero return code: '
        .str_repeat("Error: storage busy\n", 300).'Error: fetch https://deploy:s3cretPassw0rd@git.example.test/x.git failed';
    $result = ['summary' => ['failed_steps' => ['Delete the container']], 'steps' => [
        'Delete the container' => ['status' => 'failed', 'exit_code' => 2],
        'Read container removal' => ['status' => 'succeeded', 'stdout' => json_encode(['error_code' => 'instance.removal_incomplete', 'detail' => $line])]]];
    $terminal = [...destroyTerminal($operation, 'failed', $result),
        'failure' => ['failed_step' => 'Delete the container', 'detail' => 'Command exited with code 2', 'stderr_recorded' => false]];

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, $terminal);

    $error = OperationData::fromModel($operation->fresh())->error;
    expect($error['stderr_recorded'])->toBeTrue()->and($operation->fresh()->failed_step)->toBe('Delete the container')
        ->and(strlen($error['detail']))->toBeLessThanOrEqual(4096)
        ->and($error['detail'])->not->toContain('s3cretPassw0rd')->not->toContain('non-zero return code')
        ->and($error['detail'])->toStartWith("Error: storage busy\n")->toEndWith('git.example.test/x.git failed')->toContain('[REDACTED]');
});

it('records a failed container stop\'s stderr from the removal file, and keeps the removal at the runtime cleanup', function (): void {
    $clone = destroyClone(destroyDefault());
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    // A failed stop skips the deletion; its refusal is in remove.json, the one file "Read container removal" prints.
    $result = ['summary' => ['failed_steps' => ['Stop the container']], 'steps' => [
        'Stop the container' => ['status' => 'failed', 'exit_code' => 2],
        'Delete the container' => ['status' => 'skipped'],
        'Read container removal' => ['status' => 'succeeded', 'stdout' => json_encode(['error_code' => 'instance.removal_incomplete',
            'detail' => 'Stop the container: non-zero return code: Error: Failed shutting down instance'])]]];
    $terminal = [...destroyTerminal($operation, 'failed', $result),
        'failure' => ['failed_step' => 'Stop the container', 'detail' => 'Command exited with code 2', 'stderr_recorded' => false]];

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, $terminal);

    $error = OperationData::fromModel($operation->fresh())->error;
    expect($error['stderr_recorded'])->toBeTrue()->and($error['detail'])->toContain('Error: Failed shutting down instance')
        ->and($operation->fresh()->failed_step)->toBe('Stop the container')
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->failed_step)->toBe(InstanceRemovalStep::RuntimeCleanup);
});

it('takes a known refusal code of the container phase from its result file, and keeps any other code generic', function (string $step, string $written, string $code): void {
    $clone = destroyClone(destroyDefault());
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $result = ['summary' => ['failed_steps' => [$step]], 'steps' => [
        $step => ['status' => 'failed', 'exit_code' => 2],
        'Read container removal' => ['status' => 'succeeded', 'stdout' => json_encode(['error_code' => $written,
            'detail' => 'Refuse a name that a dataset holds now: instance.removal_dataset_taken'])]]];
    $terminal = [...destroyTerminal($operation, 'failed', $result),
        'failure' => ['failed_step' => $step, 'detail' => 'Command exited with code 2', 'stderr_recorded' => false]];

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, $terminal);

    expect($operation->fresh()->error_code)->toBe($code)->and($operation->fresh()->failed_step)->toBe($step)
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->error_code)->toBe($code);
})->with([
    'taken dataset at the deletion' => ['Delete the container', 'instance.removal_dataset_taken', 'instance.removal_dataset_taken'],
    'taken dataset at the stop' => ['Stop the container', 'instance.removal_dataset_taken', 'instance.removal_dataset_taken'],
    'an unknown code' => ['Delete the container', 'instance.something_else', 'instance.removal_incomplete'],
]);

it('deletes every execution copy of a removed Instance over one connection', function (): void {
    $clone = destroyClone(destroyDefault());
    foreach (range(1, 60) as $index) {
        Operation::query()->create(['kind' => 'instance.deploy', 'target_type' => 'instance', 'target_id' => $clone->id, 'node_id' => $clone->node_id,
            'status' => 'succeeded', 'input' => [], 'state' => [], 'result' => ['copy' => ['vault' => 'orbit-control-inputs', 'key' => 'deploy-copy-'.$index]]]);
    }
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $terminal = destroyTerminal($operation, 'succeeded');
    $this->socket->connects = 0;
    $this->socket->messages = [];

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, $terminal);

    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key');
    // Serve admits 50 connections from the Gateway's address a minute; one per key refused the next destroys' starts.
    expect($deleted->count())->toBeGreaterThan(60)->and($deleted)->toContain('deploy-copy-60')
        ->and($this->socket->connects)->toBe(1)->and($clone->fresh())->toBeNull();
});

it('deletes the rendered .env copies of the task copy\'s publishes, and no other Instance\'s', function (): void {
    $clone = destroyClone(destroyDefault());
    $mine = Operation::query()->create(['kind' => 'tasks.publish', 'target_type' => 'task_group', 'target_id' => 1, 'node_id' => $clone->node_id,
        'status' => 'failed', 'input' => ['instance_id' => $clone->id, 'workspace' => []], 'state' => []]);
    $other = Operation::query()->create(['kind' => 'tasks.publish', 'target_type' => 'task_group', 'target_id' => 2, 'node_id' => $clone->node_id,
        'status' => 'failed', 'input' => ['instance_id' => $clone->id + 1000, 'workspace' => []], 'state' => []]);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $this->socket->messages = [];

    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'succeeded'));

    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key');
    expect($deleted)->toContain('task-publish-environment-'.$mine->id)
        ->and($deleted)->not->toContain('task-publish-environment-'.$other->id);
});

it('leaves a destroy whose start failed for good as a failed removal that a new destroy starts again', function (): void {
    $default = destroyDefault();
    $clone = destroyClone($default);
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now()])->save();

    app(StartSwampRun::class)->refuse($operation, new ResourceOperationException('swamp.start_unavailable', 'The native workflow start could not connect.', 503));

    $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
    expect($operation->fresh()->status)->toBe(OperationStatus::Failed)
        ->and($removal->status)->toBe(InstanceRemovalStatus::Failed)
        ->and($removal->error_code)->toBe('swamp.start_unavailable')
        ->and($removal->current_step)->toBe(InstanceRemovalStep::SourcePreparation)
        ->and($removal->failed_step)->toBe(InstanceRemovalStep::SourcePreparation)
        ->and($clone->fresh()->status)->toBe(InstanceState::Removing)
        ->and($clone->runtime()->exists())->toBeTrue();

    $retry = app(StartInstanceDestroyAction::class)->execute($clone->fresh(), true);
    expect($retry->id)->not->toBe($operation->id)->and($retry->status)->toBe(OperationStatus::Queued)
        ->and($retry->input['removal_id'])->toBe($operation->input['removal_id'])
        ->and($removal->fresh()->status)->toBe(InstanceRemovalStatus::Removing);
    app(DevelopmentInstanceDestroyProjection::class)->apply($retry, destroyTerminal($retry, 'succeeded'));
    expect($clone->fresh())->toBeNull()->and($removal->fresh()->status)->toBe(InstanceRemovalStatus::Completed);
});

it('keeps the failed step of an earlier run when a retried destroy cannot start', function (): void {
    $clone = destroyClone(destroyDefault());
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    $failure = ['summary' => ['failed_steps' => ['Stop, remove Processes']], 'steps' => ['Stop, remove Processes' => ['exit_code' => 1]]];
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'failed', $failure));
    $retry = app(StartInstanceDestroyAction::class)->execute($clone->fresh(), true);
    $retry->forceFill(['status' => OperationStatus::Running, 'started_at' => now()])->save();

    app(StartSwampRun::class)->refuse($retry, new ResourceOperationException('swamp.start_unavailable', 'The native workflow start could not connect.', 503));

    $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
    expect($removal->status)->toBe(InstanceRemovalStatus::Failed)->and($removal->error_code)->toBe('swamp.start_unavailable')
        ->and($removal->current_step)->toBe(InstanceRemovalStep::RuntimeCleanup)->and($removal->failed_step)->toBe(InstanceRemovalStep::RuntimeCleanup);
});

it('wires the lifecycle destroy contribution while Conn is disabled', function (): void {
    app(ExtensionStore::class)->set('conn', false);
    $contributions = (new ReflectionProperty(InstanceLifecycleContributions::class, 'contributions'))->getValue(app(InstanceLifecycleContributions::class));
    expect(collect($contributions)->map(fn (object $contribution): string => $contribution::class)->all())->toBe([ConnInstanceLifecycle::class]);
});

/** A container clone that owns a PostgreSQL database on a Database server; its default owns another.
 * @return array{Instance, DatabaseServer, Operation, Operation}
 */
function ownedPostgresClone(): array
{
    app(ExtensionStore::class)->set('conn', true);
    app()->instance(ContainerModelRoute::class, new class implements ContainerModelRoute
    {
        public function assertReady(): void {}

        public function origin(): string
        {
            return 'http://10.44.0.3:8318';
        }

        public function key(): string
        {
            return 'placeholder-model-key';
        }
    });
    $node = containerDefaultNode();
    $process = Process::query()->forceCreate(['owner_type' => 'node', 'owner_id' => $node->id, 'name' => 'db-pg', 'runtime' => 'docker',
        'runtime_config' => ['image' => 'postgres:18', 'ports' => [$node->wireguard_ip.':5432:5432']], 'status' => 'active']);
    $server = DatabaseServer::query()->forceCreate(['slug' => 'pg', 'driver' => DatabaseDriver::Pgsql, 'node_id' => $node->id,
        'process_id' => $process->id, 'tag' => '18', 'port' => 5432, 'status' => 'active', 'root_password' => 'root-secret']);
    $defaultCreate = containerCreate(containerDefaultProject(), $node, 'default', 'pg');
    app(DevelopmentInstanceCreateProjection::class)->input($defaultCreate);
    $default = Instance::query()->findOrFail($defaultCreate->target_id);
    $default->update(['status' => InstanceState::Active, 'first_setup_pending' => false, 'branch' => 'main', 'starting_commit' => str_repeat('c', 40)]);
    $default->runtime()->get()->each->update(['seed_commit' => str_repeat('c', 40)]);
    $defaultCreate->forceFill(['status' => 'succeeded', 'finished_at' => now()])->save();
    $create = containerCreate($default->project, $node, 'feature');
    app(DevelopmentInstanceCreateProjection::class)->input($create);
    // The clone's completion mints its database copies from the create's plan (NativeInstanceCompleteInput).
    app(NativeDevelopmentInstanceInput::class)->serverDatabase($create, $create->input['direct_provisioning']['server_database']);
    $clone = Instance::query()->findOrFail($create->target_id);
    $clone->update(['status' => InstanceState::Active, 'first_setup_pending' => false, 'branch' => 'feature', 'starting_commit' => str_repeat('c', 40)]);
    $create->forceFill(['status' => 'succeeded', 'finished_at' => now()])->save();

    return [$clone, $server, $create, $defaultCreate];
}

it('deletes the owned server database create and destroy copies but keeps the default copies', function (): void {
    [$clone, $server, $create, $defaultCreate] = ownedPostgresClone();
    $default = Instance::query()->findOrFail($defaultCreate->target_id);
    $cloneIntent = $create->input['direct_provisioning']['server_database']['intent_id'];
    $defaultIntent = $defaultCreate->input['direct_provisioning']['server_database']['intent_id'];
    expect($this->socket->values)->toHaveKeys(['database-create-intent-'.$cloneIntent, 'database-create-owner-'.$cloneIntent,
        'database-create-intent-'.$defaultIntent, 'database-create-owner-'.$defaultIntent]);
    $destroy = app(StartInstanceDestroyAction::class)->execute($clone, true);
    app(DevelopmentInstanceDestroyProjection::class)->input($destroy);
    $destroyIntent = $destroy->input['direct_destroy']['database']['intent_id'];
    $batches = array_map(fn (string $batch): string => 'database-destroy-owned-'.$destroyIntent.'-'.$server->id.'-'.$batch, ['fence', 'drop', 'gone', 'restore']);
    expect($this->socket->values)->toHaveKeys($batches);
    // One copy was already removed: a caller retry must accept native not_found and continue.
    unset($this->socket->values['database-create-owner-'.$cloneIntent]);
    app(DevelopmentInstanceDestroyProjection::class)->apply($destroy, destroyTerminal($destroy, 'succeeded'));
    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key')->all();
    expect($deleted)->toContain('database-create-intent-'.$cloneIntent, 'database-create-owner-'.$cloneIntent, ...$batches)
        ->and($this->socket->values)->toHaveKeys(['database-create-intent-'.$defaultIntent, 'database-create-owner-'.$defaultIntent])
        ->and($this->socket->values)->not->toHaveKeys(['database-create-intent-'.$cloneIntent, ...$batches])
        ->and(DatabaseConnection::query()->where('owner_instance_id', $clone->id)->exists())->toBeFalse();
    app(ContainerDestroyExecutionCopies::class)->remove($destroy->fresh());
    expect($default->fresh())->not->toBeNull();
});

it('deletes a clone\'s own Valkey user and its copies, never the default\'s shared user', function (): void {
    app(ExtensionStore::class)->set('conn', true);
    app()->instance(ContainerModelRoute::class, new class implements ContainerModelRoute
    {
        public function assertReady(): void {}

        public function origin(): string
        {
            return 'http://10.44.0.3:8318';
        }

        public function key(): string
        {
            return 'placeholder-model-key';
        }
    });
    $node = containerDefaultNode();
    $process = Process::query()->forceCreate(['owner_type' => 'node', 'owner_id' => $node->id, 'name' => 'kv', 'runtime' => 'docker',
        'runtime_config' => ['image' => 'valkey/valkey:8.1', 'ports' => [$node->wireguard_ip.':6379:6379']], 'status' => 'active']);
    $server = DatabaseServer::query()->forceCreate(['slug' => 'kv', 'driver' => DatabaseDriver::Redis, 'node_id' => $node->id,
        'process_id' => $process->id, 'tag' => '8.1', 'port' => 6379, 'status' => 'active', 'root_password' => 'root-secret']);
    $defaultCreate = containerCreate(containerDefaultProject(), $node);
    $default = Instance::query()->findOrFail($defaultCreate->target_id);
    $default->update(['status' => InstanceState::Active, 'first_setup_pending' => false, 'branch' => 'main', 'starting_commit' => str_repeat('c', 40)]);
    $default->runtime()->get()->each->update(['seed_commit' => str_repeat('c', 40)]);
    $shared = DatabaseConnection::query()->create(['slug' => 'shared-redis', 'driver' => 'redis', 'node_id' => $node->id, 'database_server_id' => $server->id,
        'host' => '10.44.0.7', 'port' => 6379, 'username' => 'shared-redis', 'password' => 'default-secret']);
    $shared->users()->create(['username' => 'shared-redis', 'created_by' => 'beast', 'privileges' => 'on ~tool_* resetchannels -@all +@read -@admin']);
    DatabaseConnectionTarget::query()->create(['instance_id' => $default->id, 'prefix' => 'REDIS', 'database_connection_id' => $shared->id, 'network' => 'wireguard']);
    $create = containerCreate($default->project, $node, 'feature');
    app(DevelopmentInstanceCreateProjection::class)->input($create);
    // The clone's completion mints its Valkey user's copies from the create's plan (NativeInstanceCompleteInput).
    app(NativeDevelopmentInstanceInput::class)->serverDatabase($create, $create->input['direct_provisioning']['server_valkey']);
    $clone = Instance::query()->findOrFail($create->target_id);
    $clone->update(['status' => InstanceState::Active, 'first_setup_pending' => false, 'branch' => 'feature', 'starting_commit' => str_repeat('c', 40)]);
    $create->forceFill(['status' => 'succeeded', 'finished_at' => now()])->save();
    $intent = $create->input['direct_provisioning']['server_valkey']['intent_id'];
    expect($this->socket->values)->toHaveKeys(['database-create-intent-'.$intent, 'database-create-owner-'.$intent]);

    $destroy = app(StartInstanceDestroyAction::class)->execute($clone, true);
    app(DevelopmentInstanceDestroyProjection::class)->input($destroy);
    $drop = $this->socket->values['database-destroy-owned-'.$destroy->input['direct_destroy']['database']['intent_id'].'-'.$server->id.'-drop'];
    app(DevelopmentInstanceDestroyProjection::class)->apply($destroy, destroyTerminal($destroy, 'succeeded'));
    $deleted = collect($this->socket->messages)->where('type', 'vault.delete')->pluck('payload.key')->all();

    expect($drop)->toContain("ACL DELUSER tool-feature-valkey\n")->not->toContain('shared-redis')
        ->and($deleted)->toContain('database-create-intent-'.$intent, 'database-create-owner-'.$intent)
        ->and(DatabaseConnection::query()->where('owner_instance_id', $clone->id)->exists())->toBeFalse()
        ->and($shared->fresh())->not->toBeNull()
        ->and($shared->targets()->pluck('instance_id')->all())->toBe([$default->id])
        // A Valkey server has no replication slots: removal admission reads nothing.
        ->and($this->slots->calls)->toBe([]);
});

/** @return array<string, mixed> The removal facts that a refused admission must leave as they were. */
function slotGuardState(Instance $clone): array
{
    return ['instance' => $clone->fresh()->status, 'operations' => Operation::query()->where('kind', 'instance.destroy')->count(),
        'removals' => InstanceRemoval::query()->count(), 'routes' => Route::query()->orderBy('id')->get(['id', 'status', 'sites_published'])->toArray(),
        'holds' => DB::table('route_publication_holds')->count()];
}

it('reads the planned databases\' replication slots with the drop\'s admin client, then admits a removal without a slot', function (): void {
    [$clone, $server] = ownedPostgresClone();

    $destroy = app(StartInstanceDestroyAction::class)->execute($clone, true);
    // Every name the drop plans: the database, its test database and the test pool.
    $planned = $destroy->input['direct_destroy']['database']['servers'][0]['intent']['databases'];
    $names = implode(',', array_map(fn (string $name): string => "'{$name}'", $planned));

    expect($this->slots->calls)->toHaveCount(1);
    [$connection, $command, $stdin] = $this->slots->calls[0];
    $container = app(DockerProcessRenderer::class)->containerName($server->process);
    expect($connection->host)->toBe($server->node->wireguard_ip)->and($connection->user)->toBe($server->node->user)
        ->and($connection->connectTimeout)->toBe(2)->and($connection->commandTimeout)->toBe(5.0)
        ->and($command->timeout)->toBe(5.0)
        // As the drop runs it: `sudo: true` on the server's Node, then its admin client (Node 17's user has no Docker group).
        ->and($command->arguments)->toBe(['timeout', '4', 'sudo', '-n', 'docker', 'exec', '-i', $container, 'sh', '-c',
            'IFS= read -r PGPASSWORD && export PGPASSWORD && exec psql --no-psqlrc --host=127.0.0.1 --username="$1" --dbname="$2" --no-align --tuples-only --quiet --set=ON_ERROR_STOP=1',
            'sh', 'postgres', 'postgres'])
        ->and($command->input)->toBeNull()
        ->and($stdin)->toBe("root-secret\nSELECT 'orbit.slots';\nSELECT slot_name::text || '|' || database::text || '|' || slot_type::text || '|' || active::text FROM pg_replication_slots WHERE database IN ({$names}) ORDER BY database, slot_name;\n")
        ->and($planned)->toContain(DatabaseConnection::query()->where('owner_instance_id', $clone->id)->sole()->database)
        ->and($destroy->kind)->toBe('instance.destroy')
        ->and($clone->fresh()->status)->toBe(InstanceState::Removing);
});

it('refuses a removal whose database has a replication slot before any effect, also with --force', function (string $active): void {
    [$clone] = ownedPostgresClone();
    $database = DatabaseConnection::query()->where('owner_instance_id', $clone->id)->sole()->database;
    $this->slots->answer = fn (): CommandResult => new CommandResult(0, "orbit.slots\npowersync_feature|{$database}|logical|{$active}\n", '', 1, false);
    $before = slotGuardState($clone);
    $messages = count($this->socket->messages);

    try {
        app(StartInstanceDestroyAction::class)->execute($clone, true);
        $this->fail('The removal was admitted.');
    } catch (ResourceOperationException $refusal) {
        expect($refusal->errorCode)->toBe('instance.database_replication_slot')->and($refusal->status)->toBe(409)
            ->and($refusal->getMessage())->toContain("Database [{$database}]", 'replication slot [powersync_feature]')
            ->and($refusal->details['slots'])->toBe([['server_id' => DatabaseServer::query()->sole()->id, 'server' => 'pg', 'database' => $database,
                'slot' => 'powersync_feature', 'type' => 'logical', 'active' => $active === 'true']]);
    }

    // No Schedule trigger removal, vault copy, Operation, status, Route or hold changed.
    expect(slotGuardState($clone))->toBe($before)->and($before['instance'])->toBe(InstanceState::Active)
        ->and(count($this->socket->messages))->toBe($messages);
})->with(['active slot' => 'true', 'inactive slot' => 'false']);

it('refuses a removal when the replication slot read fails, without the admin password in the refusal', function (Closure $answer): void {
    [$clone] = ownedPostgresClone();
    $this->slots->answer = $answer;
    $before = slotGuardState($clone);

    try {
        app(StartInstanceDestroyAction::class)->execute($clone, true);
        $this->fail('The removal was admitted.');
    } catch (ResourceOperationException $refusal) {
        expect($refusal->errorCode)->toBe('instance.database_slots_unreadable')->and($refusal->status)->toBe(503)
            ->and($refusal->getMessage())->toContain('Database server [pg]')->not->toContain('root-secret')
            ->and(json_encode($refusal->details, JSON_THROW_ON_ERROR))->not->toContain('root-secret')
            ->and($refusal->getPrevious())->toBeNull();
    }

    expect(slotGuardState($clone))->toBe($before);
})->with([
    'unreachable' => fn () => fn (): never => throw new RuntimeException('ssh: connect timed out; password root-secret'),
    'client failed' => fn () => fn (): CommandResult => new CommandResult(2, '', 'psql: password authentication failed (root-secret)', 1, false),
    'no marker' => fn () => fn (): CommandResult => new CommandResult(0, '', '', 1, false),
    'unknown row' => fn () => fn (): CommandResult => new CommandResult(0, "orbit.slots\nslot|other_database|logical|true\n", '', 1, false),
    'truncated' => fn () => fn (): CommandResult => new CommandResult(0, "orbit.slots\n", '', 1, true),
]);

it('reads the replication slots again when a failed removal is retried', function (): void {
    [$clone] = ownedPostgresClone();
    $operation = app(StartInstanceDestroyAction::class)->execute($clone, true);
    app(DevelopmentInstanceDestroyProjection::class)->apply($operation, destroyTerminal($operation, 'failed',
        ['summary' => ['failed_steps' => ['Drop owned databases']], 'steps' => ['Drop owned databases' => ['exit_code' => 3]]]));
    $database = DatabaseConnection::query()->where('owner_instance_id', $clone->id)->sole()->database;
    $this->slots->answer = fn (): CommandResult => new CommandResult(0, "orbit.slots\nlate_slot|{$database}|logical|false\n", '', 1, false);
    $before = slotGuardState($clone);

    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($clone->fresh(), true)))->toBe('instance.database_replication_slot')
        ->and(slotGuardState($clone))->toBe($before)->and($before['instance'])->toBe(InstanceState::Removing)
        ->and($this->slots->calls)->toHaveCount(2);
});

it('names the planned databases in the slot read only through the drop\'s identifier check and quoting', function (): void {
    expect(app(DatabaseStatements::class)->replicationSlots(['app', 'app_test_1']))
        ->toContain("WHERE database IN ('app','app_test_1')");

    try {
        app(DatabaseStatements::class)->replicationSlots(["app') OR ('1'='1"]);
        $this->fail('A quoted name reached the statement.');
    } catch (ResourceOperationException $refusal) {
        expect($refusal->errorCode)->toBe('database.server_admin_invalid');
    }
});

it('preserves the registration and storage of a production release before and after its first receipt', function (bool $verified): void {
    $instance = destroyDefault();
    $instance->forceFill(['production_release_started_at' => now(), 'production_release' => $verified
        ? ['live' => str_repeat('a', 40), 'old' => null, 'artifact' => str_repeat('b', 64)] : null])->save();
    $count = Operation::query()->count();
    expect(containerRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($instance, true)))->toBe('operation.kind_unavailable')
        ->and(containerRefusal(fn () => app(StartInstanceUnregisterAction::class)->execute($instance)))->toBe('operation.kind_unavailable')
        ->and(Operation::query()->count())->toBe($count)
        ->and($instance->fresh())->not->toBeNull();
})->with([false, true]);

it('settles a removal step only by a terminal receipt, never by a content failure, an expiry or a refusal', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyOrderBus(function (string $subject): object {
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry();
        }

        return str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.') ? (object) [] : new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => ['action' => 'incus.instance.read', 'target' => (string) $clone->node_id,
        'operation' => $operation->id.':read', 'status' => 'output', 'stdout' => destroyRead()]]);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => ['action' => 'ufw.rule.list', 'target' => (string) $clone->node_id,
        'operation' => $operation->id.':rules', 'status' => 'output', 'stdout' => '{"rules":[]}']]);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $line = ['action' => 'incus.instance.ensure', 'target' => (string) $clone->node_id, 'operation' => $operation->id.':stop'];

    foreach ([['status' => 'failed', 'code' => 'blob.missing'], ['status' => 'failed', 'code' => 'executor.order_expired'],
        ['status' => 'refused', 'reason' => 'action_not_enabled']] as $fields) {
        $engine->onReceipt(['node' => $clone->node_id, 'line' => [...$line, ...$fields]]);
    }
    expect($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'stop')->firstOrFail()->status)->toBe('sent');

    destroyAnswer($engine, $operation);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded);
});

/** A signed destroy of a clone that owns Route 42 on its Node, with the after-state the admission renders for the engine. */
function routeOwningDestroy(Instance $clone, array $engine = []): Operation
{
    $operation = signedDestroy($clone);
    $input = $operation->input;
    $node = $clone->node_id;
    data_set($input, 'members.0.route_id', 42);
    data_set($input, 'native_destroy.route_mutations.restore.routes', [['route_id' => 42, 'domain' => 'feature.outside.test', 'node_ids' => [$node]]]);
    data_set($input, 'native_destroy.route_mutations.forward', ['routes' => [],
        'publications' => [['node_id' => $node, 'user' => 'orbit']], 'cleanup' => [['node_id' => $node, 'user' => 'orbit', 'scope' => 'app-instance-'.$clone->id]],
        'lan' => [], 'ingress' => [], 'retire_lan' => [], 'retire_ingress' => []]);
    $input['route_engine'] = $engine === [] ? [$node => [
        'caddy' => ['from_sha256' => hash('sha256', "feature.outside.test {\n}\nother.test {\n}\n"), 'content' => "other.test {\n}\n"],
        'pools' => [['version' => '8.4', 'content' => "[other]\n", 'from' => "[feature]\n[other]\n"]],
        'dns' => ['records' => ['from_sha256' => hash('sha256', "a\nb\n"), 'content' => "b\n"], 'catalog' => ['from_sha256' => hash('sha256', "{\"a\":1}\n"), 'content' => "{}\n"]],
    ]] : $engine;
    $input['route_engine_hold'] = ['publications' => [['node_id' => $node, 'serves_routes' => true]]];
    $input['route_guards'] = [$node => ['caddy' => hash('sha256', "feature.outside.test {\n}\nother.test {\n}\n"), 'caddy_content' => "feature.outside.test {\n}\nother.test {\n}\n",
        'php_versions' => '8.4', 'php_versions_after' => '8.4', 'php:8.4' => "[feature]\n[other]\n", 'records' => hash('sha256', "a\nb\n"), 'catalog_file' => hash('sha256', "{\"a\":1}\n")]];
    $operation->input = $input;

    return $operation;
}

/** The clone's Node as route.destroy's production gate requires: it serves the Route (app-dev) and answers its names (vpn). */
function destroyRouteRoles(Instance $clone): void
{
    foreach (['app-dev', 'vpn'] as $role) {
        $clone->node->roles()->updateOrCreate(['role' => $role], ['status' => 'active']);
    }
}

/** The host primitives engine route.destroy's composition sends, which a Node reports to take the withdrawal, beside the removal's. */
const DestroyRoutePrimitives = [...DestroyActions, 'file.read', 'config.apply', 'http.probe', 'account.read'];

it('withdraws an owned private Route with engine route.destroy\'s primitives before the signed removal, and frees its Nodes in between', function (): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyRoutePrimitives);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    destroyRouteRoles($clone);
    $operation = routeOwningDestroy($clone);
    $node = $clone->node_id;
    $flow = app(InstanceDestroyEngineFlow::class);
    $account = ['state' => 'present', 'user' => 'orbit', 'uid' => 1000, 'gid' => 1001, 'group' => 'staff', 'home' => '/home/orbit'];
    $file = static fn (string $content): string => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content)], JSON_THROW_ON_ERROR);
    $run = new EngineRun($operation->id, array_map(static fn (string $output): OperationEngineStep => (new OperationEngineStep)->forceFill(['status' => 'done', 'output' => $output]), [
        "account-{$node}" => json_encode($account, JSON_THROW_ON_ERROR), 'dnsread-0-records' => $file("a\nb\n"), 'dnsread-0-catalog' => $file("{\"a\":1}\n"),
        "caddyread-{$node}" => $file("feature.outside.test {\n}\nother.test {\n}\n"), "poolread-{$node}-0" => $file("[feature]\n[other]\n"),
    ]), 0, null);

    // The removal's read and lists are checked first, so a refused list changes nothing, the Route included. No DNS grace: a
    // destroyed name has no new target, so the Caddyfile is read once the DNS is written.
    expect(array_map(static fn ($step): array => [$step->name, $step->action, $step->after], $flow->steps($operation)))->toBe([
        ['read', 'incus.instance.read', []],
        ['check', 'instance.destroy_check', ['read']],
        ['rules', 'ufw.rule.list', ['check']],
        ['ruleplan', 'instance.destroy_check', ['rules']],
        ["account-{$node}", 'account.read', ['ruleplan']],
        ["identity-{$node}", 'route.guard', ["account-{$node}"]],
        ['dnsread-0-records', 'file.read', ['ruleplan']],
        ['dnsunlink-0-records', 'file.ensure', ['dnsread-0-records', "identity-{$node}"]],
        ['dnsread-0-catalog', 'file.read', ['ruleplan']],
        ['dnsunlink-0-catalog', 'file.ensure', ['dnsread-0-catalog', "identity-{$node}"]],
        ['dns-0', 'config.apply', ['dnsunlink-0-records', 'dnsunlink-0-catalog']],
        ["caddyread-{$node}", 'file.read', ["identity-{$node}", 'dns-0']],
        ["poolread-{$node}-0", 'file.read', ["identity-{$node}", 'dns-0']],
        ["guard-{$node}", 'route.guard', ["caddyread-{$node}", "identity-{$node}", "poolread-{$node}-0"]],
        ["caddyunlink-{$node}", 'file.ensure', ["guard-{$node}"]],
        ["withdraw-{$node}", 'config.apply', ["caddyunlink-{$node}"]],
        ["poll-{$node}", 'http.probe', ["withdraw-{$node}"]],
        ["pools-{$node}", 'config.apply', ["poll-{$node}"]],
        ["caddyback-{$node}", 'config.apply', ["withdraw-{$node}"]],
        ["leaf-{$node}-0", 'file.ensure', ["pools-{$node}"]],
        ["leafhome-{$node}-0", 'file.ensure', ["pools-{$node}"]],
        ["sibling-{$node}", 'route.probe', ["leaf-{$node}-0", "leafhome-{$node}-0"]],
        ['release', 'route.release', ['dns-0', "sibling-{$node}"]],
        ...array_slice(array_map(static fn ($step): array => [$step->name, $step->action, $step->after], $flow->steps($operation)), 23),
    ])->and(array_slice(array_map(static fn ($step): string => $step->name, $flow->steps($operation)), 23))->toBe(array_slice(DestroyRemovalSteps, 4))
        ->and($flow->steps($operation)[23]->name)->toBe('stop')->and($flow->steps($operation)[23]->after)->toBe(['release'])->and(app(EngineKinds::class)->routes($operation))->toBeTrue()
        ->and($flow->local($operation, "guard-{$node}", $run))->toBe('the Caddyfile holds the render it was captured from')
        ->and($flow->input($operation, "withdraw-{$node}", $run)['files'])->toBe([['path' => '/etc/caddy/Caddyfile', 'content' => ['blob' => ['content' => "other.test {\n}\n"]],
            'from_sha256' => hash('sha256', "feature.outside.test {\n}\nother.test {\n}\n"), 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]])
        ->and($flow->input($operation, "pools-{$node}", $run)['files'][0])->toMatchArray(['path' => '/etc/php/8.4/fpm/pool.d/orbit-scopes.conf', 'content' => ['blob' => ['content' => "[other]\n"]],
            'from_sha256' => hash('sha256', "[feature]\n[other]\n")])
        ->and($flow->input($operation, "leafhome-{$node}-0", $run)['path'])->toBe('/home/orbit/.orbit/certificates/app-instance-'.$clone->id)
        ->and($flow->input($operation, 'dns-0', $run)['files'][0])->toMatchArray(['path' => '/etc/dnsmasq.d/orbit-records.conf', 'content' => ['blob' => ['content' => "b\n"]],
            'from_sha256' => hash('sha256', "a\nb\n")])
        ->and($flow->needed($operation, 'dnsunlink-0-records', $run))->toBeFalse()
        ->and($flow->needed($operation, 'release', $run))->toBeTrue();
});

it('refuses a Caddyfile changed outside the clone\'s Routes before any write, as engine route.destroy does', function (): void {
    $clone = destroyClone(destroyDefault());
    // A Node that reads no content keeps the whole-render guard.
    destroyBus()->shouldReceive('nodeFeatures')->andReturn([]);
    $operation = routeOwningDestroy($clone);
    $node = $clone->node_id;
    $run = new EngineRun($operation->id, ["caddyread-{$node}" => (new OperationEngineStep)->forceFill(['status' => 'done',
        'output' => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', "changed\n")], JSON_THROW_ON_ERROR)])], 0, null);

    expect(fn () => app(InstanceDestroyEngineFlow::class)->local($operation, "guard-{$node}", $run))
        ->toThrow(EngineStepRefusal::class, "The Caddyfile on Node {$node} changed outside this Route.");
});

it('fails an Operation bound before the composed withdrawal as main fails a withdrawal, and never publishes a predating action', function (string $state): void {
    $clone = destroyClone(destroyDefault());
    $clone->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => 'feature.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $node = $clone->node_id;
    $sent = [];
    destroyOrderBus(function (string $subject, mixed $payload) use ($node, &$sent): object {
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry(DestroyRoutePrimitives);
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            return (object) [];
        }
        if ($subject === "orbit.node.{$node}.orders" && $payload instanceof Payload) {
            $sent[] = json_decode((string) base64_decode(explode('.', $payload->body)[0], true), true, flags: JSON_THROW_ON_ERROR);
        }

        return new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    // The steps main bound before this release: dns-<node> and withdraw-<node> on the predating actions, then sibling, release, remove.
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id);
    $template = (clone $rows)->where('name', 'read')->firstOrFail();
    (clone $rows)->delete();
    $old = static fn (string $name, string $action, array $after, string $target): array => [...collect($template->getAttributes())->except(['id', 'created_at', 'updated_at'])->all(),
        'name' => $name, 'action' => $action, 'target' => $target, 'after' => json_encode($after), 'status' => 'pending', 'sends' => 0, 'node_id' => $action === 'route.probe' || $action === 'route.release' ? 0 : $node,
        'budget_ms' => 600_000, 'resend_ms' => 15_000];
    OperationEngineStep::query()->insert([$old("dns-{$node}", 'dns.publish_records', [], (string) $node), $old("withdraw-{$node}", 'route.withdraw_site', ["dns-{$node}"], (string) $node),
        $old("sibling-{$node}", 'route.probe', ["withdraw-{$node}"], 'gateway'), $old('release', 'route.release', ["dns-{$node}", "sibling-{$node}"], 'gateway'),
        $old('remove', 'instance.destroy', ['release'], (string) $clone->id)]);
    (clone $rows)->where('name', 'remove')->update(['after' => json_encode(['release'])]);
    $now = Engine::nowMs();
    $published = static fn (string $name, int $expires): int => (clone $rows)->where('name', $name)->update(['status' => 'sent', 'sends' => 1,
        'first_sent_ms' => $now - 40_000, 'first_order_expires_ms' => $expires, 'resend_at_ms' => $now - 1_000]);
    $engine = app(Engine::class);
    match ($state) {
        // Published by the release before: its receipt is outstanding, and the deadline asks for a resend.
        'already sent' => $published("dns-{$node}", $now + 600_000),
        // Its DNS step done, the withdrawal published before the deploy: its applied receipt arrives before any retry.
        'receipt before retry' => [(clone $rows)->where('name', "dns-{$node}")->update(['status' => 'done', 'sends' => 1, 'done_ms' => $now - 50_000]),
            $published("withdraw-{$node}", $now + 600_000)],
        // Published so long ago that a resend would fall outside the Node journal's replay window.
        'outside the replay window' => $published("dns-{$node}", $now - 10 * 86_400_000),
        default => null,
    };
    if ($state === 'receipt before retry') {
        $engine->onReceipt(['node' => $node, 'line' => ['action' => 'route.withdraw_site', 'target' => (string) $node,
            'operation' => $operation->id.":withdraw-{$node}", 'status' => 'applied', 'changes' => 3]]);
    }
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $this->travel(31)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $this->travel(31)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    $operation->refresh();
    $status = static fn (string $name): ?string => (clone $rows)->where('name', $name)->value('status');
    expect(array_intersect(array_column($sent, 'action'), ['dns.publish_records', 'route.withdraw_site', 'instance.destroy']))->toBe([]);
    match ($state) {
        // Never published: each retired step fails at once, and the clone and its Route stay for a fresh admission.
        'pending', 'receipt before retry' => expect($operation->status)->toBe(OperationStatus::Failed)
            ->and((clone $rows)->whereIn('action', ['dns.publish_records', 'route.withdraw_site', 'instance.destroy'])->whereIn('status', ['pending', 'sent'])->count())->toBe(0)
            ->and($state === 'pending' ? $operation->error_code : $status("withdraw-{$node}"))->toBe($state === 'pending' ? 'route.withdrawal_failed' : 'done')
            ->and($status('remove'))->toBe('failed')
            ->and(Route::query()->find($route->id))->not->toBeNull()->and(Instance::query()->find($clone->id))->not->toBeNull(),
        // Published so long ago that its drain passed: no receipt can still come, so it fails retryable and frees the Instance.
        'outside the replay window' => expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('route.withdrawal_failed')
            ->and($operation->lock_key)->toBeNull()->and($status("dns-{$node}"))->toBe('failed'),
        // Published before the release: it may still act on its Node, so it keeps the fence until its own receipt; no resend is signed.
        default => expect($operation->status)->toBe(OperationStatus::Running)->and($status("dns-{$node}"))->toBe('sent')
            ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id))
            ->and(Instance::query()->find($clone->id))->not->toBeNull(),
    };
})->with(['pending', 'already sent', 'receipt before retry', 'outside the replay window']);

it('keeps an Operation bound before this release fenced at its published remove until that remove\'s own receipt', function (string $first): void {
    $clone = destroyClone(destroyDefault());
    $clone->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => 'feature.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $node = $clone->node_id;
    $sent = [];
    destroyOrderBus(function (string $subject, mixed $payload) use ($node, &$sent): object {
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry(DestroyRoutePrimitives);
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            return (object) [];
        }
        if ($subject === "orbit.node.{$node}.orders" && $payload instanceof Payload) {
            $sent[] = json_decode((string) base64_decode(explode('.', $payload->body)[0], true), true, flags: JSON_THROW_ON_ERROR);
        }

        return new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    // The steps main bound before this release: dns-<node> and withdraw-<node> on the predating actions, then sibling, release, remove.
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id);
    $template = (clone $rows)->where('name', 'read')->firstOrFail();
    (clone $rows)->delete();
    $old = static fn (string $name, string $action, array $after, string $target): array => [...collect($template->getAttributes())->except(['id', 'created_at', 'updated_at'])->all(),
        'name' => $name, 'action' => $action, 'target' => $target, 'after' => json_encode($after), 'status' => 'pending', 'sends' => 0, 'node_id' => $action === 'route.probe' || $action === 'route.release' ? 0 : $node,
        'budget_ms' => 600_000, 'resend_ms' => 15_000];
    OperationEngineStep::query()->insert([$old("dns-{$node}", 'dns.publish_records', [], (string) $node), $old("withdraw-{$node}", 'route.withdraw_site', ["dns-{$node}"], (string) $node),
        $old("sibling-{$node}", 'route.probe', ["withdraw-{$node}"], 'gateway'), $old('release', 'route.release', ["dns-{$node}", "sibling-{$node}"], 'gateway'),
        $old('remove', 'instance.destroy', ['release'], (string) $clone->id)]);
    (clone $rows)->where('name', 'remove')->update(['after' => json_encode(['release'])]);
    // Before the deploy: the DNS and withdrawal steps done on main's actions, the release done, and remove published.
    $now = Engine::nowMs();
    (clone $rows)->whereIn('name', ["dns-{$node}", "withdraw-{$node}", "sibling-{$node}", 'release'])->update(['status' => 'done', 'sends' => 1, 'first_sent_ms' => $now - 60_000, 'done_ms' => $now - 50_000]);
    (clone $rows)->where('name', 'release')->update(['output' => json_encode(['route_hold_released' => true, 'http_status' => '200'])]);
    // The old release claimed the order: published (its expiry recorded), or claimed and then lost before the bus took it, or
    // expired on the bus undelivered. The Gateway cannot tell these apart.
    $expires = $first === 'an order that expired undelivered' ? $now - 30_000 : $now + 5_000;
    (clone $rows)->where('name', 'remove')->update(['status' => 'sent', 'sends' => 1, 'first_sent_ms' => $now - 40_000,
        'first_order_expires_ms' => $expires, 'resend_at_ms' => $now - 1_000]);
    $engine = app(Engine::class);
    $receipt = fn (string $status, array $more = []) => $engine->onReceipt(['node' => $node, 'line' => ['action' => 'instance.destroy', 'target' => (string) $clone->id,
        'operation' => $operation->id.':remove', 'status' => $status, ...$more]]);
    $deadline = fn () => $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    match ($first) {
        'a success receipt' => $receipt('done'),
        'a deadline' => $deadline(),
        'a failure receipt' => $receipt('failed', ['code' => 'instance.removal_stop_failed']),
        // Neither ever answers: the fence holds until the order's expiry plus the step's budget, then the Operation fails retryable.
        default => [$deadline(), expect($operation->refresh()->status)->toBe(OperationStatus::Running)
            ->and((clone $rows)->where('name', 'remove')->value('resend_at_ms'))->toBe($expires + 600_000),
            $this->travelTo(Carbon::createFromTimestampMs($expires + 600_001)), $deadline()],
    };

    $operation->refresh();
    $retired = (clone $rows)->whereIn('action', ['dns.publish_records', 'route.withdraw_site'])->pluck('status')->unique()->all();
    expect($retired)->toBe(['done'])
        ->and(array_intersect(array_column($sent, 'action'), ['dns.publish_records', 'route.withdraw_site']))->toBe([]);
    // main's published `remove` may still be deleting on its Node: it keeps the Instance's fence, no resend is signed, and only its
    // own terminal receipt decides the Operation, as on main.
    expect(array_column($sent, 'action'))->not->toContain('instance.destroy');
    match ($first) {
        'a success receipt' => expect($operation->status)->toBe(OperationStatus::Succeeded)->and($operation->result)->toMatchArray(['removed' => true])
            ->and(Instance::query()->find($clone->id))->toBeNull(),
        'a deadline' => expect($operation->status)->toBe(OperationStatus::Running)->and((clone $rows)->where('name', 'remove')->value('status'))->toBe('sent')
            ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id)),
        'a failure receipt' => expect($operation->status)->toBe(OperationStatus::Failed)
            ->and($operation->result)->toMatchArray(['removed' => false, 'failed_step' => 'Stop the container', 'error_code' => 'instance.removal_incomplete'])
            ->and($operation->result)->not->toHaveKey('withdrawal_error_code'),
        // Never stranded: it fails with main's retryable code, the lock goes, and the reaper or a fresh destroy runs the composed steps.
        default => expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
            ->and($operation->result)->toMatchArray(['removed' => false, 'failed_step' => 'Delete the container', 'error_code' => 'instance.removal_incomplete'])
            ->and(InstanceRemovalReaper::stuck(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])))->toBeFalse()
            ->and($clone->refresh()->status)->toBe(InstanceState::Removing),
    };
})->with(['a success receipt', 'a deadline', 'a failure receipt', 'a claimed order never delivered', 'an order that expired undelivered']);

it('composes the clone removal without a Route from catalogue primitives, each gated on its action and features', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = signedDestroy($clone);
    $node = (string) $clone->node_id;
    $steps = app(InstanceDestroyEngineFlow::class)->steps($operation);
    $by = array_column(array_map(static fn ($step): array => ['name' => $step->name, 'step' => $step], $steps), 'step', 'name');

    expect(array_column($steps, 'name'))->toBe(DestroyRemovalSteps)
        ->and(array_values(array_unique(array_filter(array_map(static fn ($step): ?string => $step->node > 0 ? $step->action : null, $steps)))))
        ->toBe(['incus.instance.read', 'ufw.rule.list', 'incus.instance.ensure', 'incus.device.ensure', 'incus.acl.ensure', 'incus.volume.list', 'ufw.ensure_rule', 'discard', 'file.ensure'])
        ->and(array_values(array_unique(array_merge(...array_map(static fn ($step): array => $step->features, $steps)))))->toBe(array_values(array_diff(DestroyFeatures,
            ['incus.volume.ensure_fenced', 'incus.volume.absent_snapshots'])))
        ->and(array_values(array_filter($steps, static fn ($step): bool => $step->action === 'instance.destroy')))->toBe([])
        // Every Node step but discard targets the Node; discard takes the Instance's own lock, as sleep and wake do.
        ->and(array_values(array_unique(array_map(static fn ($step): string => $step->target, array_filter($steps, static fn ($step): bool => $step->node > 0 && $step->name !== 'discard')))))->toBe([$node])
        ->and($by['discard']->target)->toBe((string) $clone->id)
        // One chain in main's order: each step waits for the one before it, so a failure leaves in place what main's left.
        ->and(array_map(static fn ($step): array => $step->after, array_slice($steps, 1)))->toBe(array_map(static fn (string $name): array => [$name], array_slice(DestroyRemovalSteps, 0, -1)));
});

it('stops, detaches and deletes the container as main did, and removes what the lists name', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = signedDestroy($clone);
    $flow = app(InstanceDestroyEngineFlow::class);
    $name = 'instance-'.$clone->id;
    $project = $operation->input['container_destroy']['project'];
    $rule = ['action' => 'allow', 'route' => true, 'interface_in' => 'wg0', 'interface_out' => 'orbitinst0', 'source' => 'any', 'destination' => '10.253.0.12',
        'port' => '3773', 'protocol' => 'tcp', 'comment' => "orbit:instance-{$clone->id}-t3"];
    $run = static fn (array $outputs): EngineRun => new EngineRun($operation->id, array_map(static fn (string $output): OperationEngineStep => (new OperationEngineStep)
        ->forceFill(['status' => 'done', 'output' => $output]), $outputs), 0, null);
    $inner = ['key' => 'inner-pool', 'pool' => 'orbit-instances', 'source' => 'inner-'.$clone->id, 'path' => '/srv/inner-pool', 'origin' => 'instance'];
    $frozen = $run(['read' => destroyRead(['status' => 'Frozen', 'disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance'], $inner]]),
        'rules' => json_encode(['rules' => [$rule]]), 'volumes' => '{"volumes":[]}']);
    $absent = $run(['read' => '{"state":"absent"}', 'rules' => '{"rules":[]}', 'volumes' => '{"volumes":[]}']);
    $stopped = $run(['read' => destroyRead(['status' => 'Stopped'])]);

    expect($flow->needed($operation, 'stop', $frozen))->toBeTrue()->and($flow->needed($operation, 'stop', $stopped))->toBeFalse()
        ->and($flow->needed($operation, 'stop', $absent))->toBeFalse()->and($flow->needed($operation, 'delete', $absent))->toBeFalse()
        ->and($flow->needed($operation, 'detach-0', $frozen))->toBeTrue()->and($flow->needed($operation, 'detach-1', $frozen))->toBeFalse()
        ->and($flow->needed($operation, 'rule-0', $frozen))->toBeTrue()->and($flow->needed($operation, 'rule-1', $frozen))->toBeFalse()
        ->and($flow->input($operation, 'stop', $frozen))->toBe(['project' => $project, 'name' => $name, 'state' => 'stopped', 'force' => true, 'timeout_seconds' => 300])
        ->and($flow->input($operation, 'detach-0', $frozen))->toBe(['project' => $project, 'instance' => $name, 'device' => 'inner-pool', 'state' => 'absent', 'timeout_ms' => 60_000])
        // Forced, as main's `incus delete --force`: a clone that started again after `stop` still goes.
        ->and($flow->input($operation, 'delete', $frozen))->toBe(['project' => $project, 'name' => $name, 'state' => 'absent', 'force' => true, 'timeout_seconds' => 300])
        ->and($flow->input($operation, 'relist', $frozen))->toBe(['project' => $project, 'pool' => 'orbit-instances', 'timeout_ms' => 30_000, 'name_prefix' => $name])
        ->and($flow->needed($operation, 'stop', $run(['read' => destroyRead(['ephemeral' => true])])))->toBeFalse()
        ->and($flow->input($operation, 'rules', $frozen))->toBe(['comment_prefix' => "orbit:instance-{$clone->id}-"])
        ->and($flow->input($operation, 'rule-0', $frozen))->toBe([...$rule, 'ensure' => 'absent'])
        ->and($flow->input($operation, 'acl', $frozen))->toBe(['project' => 'default', 'name' => $name, 'state' => 'absent', 'timeout_ms' => 60_000])
        ->and($flow->input($operation, 'discard', $frozen))->toBe(['legacy' => true])
        ->and($flow->input($operation, 'file-power', $frozen))->toBe(['state' => 'absent', 'path' => '/var/lib/orbit/executor/power/'.$clone->id, 'recursive' => true])
        ->and($flow->input($operation, 'file-mirror', $frozen)['path'])->toBe("/var/lib/orbit/instance-repositories/{$clone->id}.git")
        ->and($flow->local($operation, 'guard', $frozen))->toBe('unprotected')
        ->and($flow->local($operation, 'guard', $run(['read' => destroyRead(['config' => ['security.protection.delete' => 'false']])])))->toBe('unprotected')
        ->and($flow->local($operation, 'check', $frozen))->toBe('checked')->and($flow->local($operation, 'plan', $frozen))->toBe('planned');
});

it('refuses as main did: a foreign container, a profile volume, an unaddressable rule, an owned resource still listed', function (string $step, array $outputs): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = signedDestroy($clone);
    $outputs = array_map(static fn (string $output): string => str_replace('NAME', 'instance-'.$clone->id, $output), $outputs);
    $run = new EngineRun($operation->id, array_map(static fn (string $output): OperationEngineStep => (new OperationEngineStep)->forceFill(['status' => 'done', 'output' => $output]), $outputs), 0, null);

    expect(fn () => app(InstanceDestroyEngineFlow::class)->local($operation, $step, $run))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('instance.removal_incomplete'));
})->with([
    'a virtual machine' => ['check', ['read' => destroyRead(['type' => 'virtual-machine'])]],
    'another pool' => ['check', ['read' => destroyRead(['disks' => [['key' => 'root', 'pool' => 'other', 'source' => null, 'path' => '/', 'origin' => 'instance']]])]],
    'a profile\'s custom volume' => ['check', ['read' => destroyRead(['disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance'],
        ['key' => 'data', 'pool' => 'orbit-instances', 'source' => 'shared', 'path' => '/data', 'origin' => 'profile']]])]],
    'an unaddressable rule' => ['ruleplan', ['rules' => '{"rules":[{"unaddressable":true,"comment":"orbit:instance-1-old"}]}']],
    'more rules than slots' => ['ruleplan', ['rules' => json_encode(['rules' => array_fill(0, 17, ['action' => 'allow'])])]],
    'the container volume still listed' => ['verify', ['relist' => '{"volumes":[{"type":"container","name":"NAME"}]}']],
    // A protected container refuses after its stop, as main's delete refused it: its disks stay attached.
    'a protected container' => ['guard', ['read' => destroyRead(['config' => ['security.protection.delete' => 'true']])]],
    'a container protected by yes' => ['guard', ['read' => destroyRead(['config' => ['security.protection.delete' => 'yes']])]],
    'a container protected by TRUE' => ['guard', ['read' => destroyRead(['config' => ['security.protection.delete' => 'TRUE']])]],
    'a container protected by On' => ['guard', ['read' => destroyRead(['config' => ['security.protection.delete' => 'On']])]],
    'a container protected by 1' => ['guard', ['read' => destroyRead(['config' => ['security.protection.delete' => '1']])]],
    // An inventory is never read as empty: a missing or mistyped answer refuses before any step is skipped or success projected.
    'a rule list without its rules' => ['ruleplan', ['rules' => '{}']],
    'a rule list of another shape' => ['ruleplan', ['rules' => '{"rules":"none"}']],
    'a volume list without its volumes' => ['verify', ['relist' => '{"other":[]}']],
    'a volume without its type' => ['verify', ['relist' => '{"volumes":[{"name":"NAME"}]}']],
    'a read without its state' => ['check', ['read' => '{"status":"Running"}']],
    'a read without its disks' => ['check', ['read' => '{"state":"present","status":"Running","type":"container","ephemeral":false,"config":{}}']],
    'a read that is not JSON' => ['check', ['read' => 'absent']],
]);

it('projects the failed operation\'s own step: the stop, the forced delete that stops an ephemeral clone, or main\'s remove that failed its stop', function (string $name, string $code, ?string $read, string $label): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = signedDestroy($clone);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id)]])->save();
    $steps = ['failed' => (new OperationEngineStep)->forceFill(['name' => $name, 'node_id' => $clone->node_id, 'status' => 'failed', 'error_code' => $code])];
    if ($read !== null) {
        $steps = ['read' => (new OperationEngineStep)->forceFill(['name' => 'read', 'node_id' => $clone->node_id, 'status' => 'done', 'output' => $read]), $name => $steps['failed']];
    } else {
        $steps = [$name => $steps['failed']];
    }

    app(DevelopmentInstanceDestroyProjection::class)->applyEngine($operation, new EngineRun($operation->id, $steps, 1_800_000_000_000, 1_800_000_001_000));

    expect($operation->refresh()->result)->toMatchArray(['removed' => false, 'failed_step' => $label, 'error_code' => 'instance.removal_incomplete']);
})->with([
    'the stop' => ['stop', 'incus.operation_failed', null, 'Stop the container'],
    'the forced delete of a running ephemeral clone' => ['delete', 'incus.operation_failed', destroyRead(['ephemeral' => true]), 'Stop the container'],
    'the delete of a stopped clone' => ['delete', 'incus.operation_failed', destroyRead(['status' => 'Stopped']), 'Delete the container'],
    'the delete of a clone the stop left running' => ['delete', 'incus.operation_failed', destroyRead(), 'Delete the container'],
    'main\'s remove that failed its stop' => ['remove', 'instance.removal_stop_failed', null, 'Stop the container'],
    'main\'s remove that failed its delete' => ['remove', 'instance.removal_incomplete', null, 'Delete the container'],
]);

it('refuses the named differences before the container goes: a dependent disk at its detach, a read over the reply bound', function (string $step, string $code, array $answered): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'nudge', 'scheduleDeadline');
    $bus->shouldReceive('publishOrder')->andReturnUsing(static fn (int $node, SignedExecutorOrder $order, Closure $claim): bool => $claim());
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $dependent = ['key' => 'data', 'pool' => 'orbit-instances', 'source' => 'data-'.$clone->id, 'path' => '/data', 'origin' => 'instance'];
    $read = destroyRead(['disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance'], $dependent]]);

    $sent = destroyAnswer(app(Engine::class), $operation, ['read' => $step === 'read' ? ['status' => 'failed', 'code' => $code] : ['status' => 'output', 'stdout' => $read],
        $step => ['status' => 'failed', 'code' => $code]]);

    expect($sent)->toBe($answered)->and($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('instance.removal_incomplete')->and($operation->failed_step)->toBe('Delete the container')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'delete')->value('status'))->toBe('pending')
        ->and($clone->fresh()?->status)->toBe(InstanceState::Removing);
})->with([
    'a dependent disk the Instance owns' => ['detach-0', 'incus.device_dependent', ['read', 'rules', 'stop', 'detach-0']],
    'a read over the 60 KiB reply bound' => ['read', 'incus.output_too_large', ['read']],
]);

it('leaves in place what main left when a step fails: a held inner volume keeps the ACL, the rules, the freeze state and the files', function (): void {
    $default = destroyDefault();
    $clone = destroyClone($default);
    $clone->runtime()->update(['inner_volume' => 'inner-'.$clone->id]);
    $clone->refresh();
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'nudge', 'scheduleDeadline');
    $sent = [];
    $bus->shouldReceive('publishOrder')->andReturnUsing(function (int $node, SignedExecutorOrder $order, Closure $claim) use (&$sent): void {
        $claim();
        $sent[] = explode(':', json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true)['operation'])[1];
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $engine = app(Engine::class);
    $inner = ['key' => 'inner-pool', 'pool' => 'orbit-instances', 'source' => 'inner-'.$clone->id, 'path' => '/srv/inner-pool', 'origin' => 'instance'];
    $answered = destroyAnswer($engine, $operation, [
        'read' => ['status' => 'output', 'stdout' => destroyRead(['disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance'], $inner]])],
        'volumes' => ['status' => 'output', 'stdout' => json_encode(['volumes' => [['type' => 'custom', 'name' => "spare-inner-{$clone->id}-seed-ab12"]]])],
        'inner' => ['status' => 'failed', 'code' => 'incus.volume_in_use'],
    ]);
    $status = static fn (string $name): ?string => OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $name)->value('status');

    // The lists first; the container went, its disk detached first; the inner volume refused; nothing after it ran, as main stopped at its first failure.
    expect($answered)->toBe(['read', 'volumes', 'rules', 'stop', 'detach-0', 'delete', 'inner'])->and($sent)->toBe($answered)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('instance.removal_incomplete')
        ->and($operation->failed_step)->toBe('Delete the container')
        ->and(array_map($status, ['build', 'spare-0', 'acl', 'rule-0', 'discard', 'file-mail', 'file-power']))->toBe(array_fill(0, 7, 'pending'))
        ->and($clone->fresh()?->status)->toBe(InstanceState::Removing)
        // Only this Instance's spares are listed, by their prefix, so no other volume of the pool reaches the reply.
        ->and(app(InstanceDestroyEngineFlow::class)->input($operation, 'volumes', new EngineRun($operation->id, [], 0, null))['name_prefix'])->toBe("spare-inner-{$clone->id}-")
        ->and(app(InstanceDestroyEngineFlow::class)->input($operation, 'build', new EngineRun($operation->id, [], 0, null))['name'])->toBe("build-inner-{$clone->id}");
});

/**
 * A destroy of a clone with an inner volume on a bus that answers each order through `destroyAnswer`, recording each sent order.
 *
 * @return array{0: Operation, 1: Closure(array<string, array<string, mixed>>): list<string>, 2: Closure(): list<array<string, mixed>>}
 */
function listedDestroy(Instance $clone): array
{
    $clone->runtime()->update(['inner_volume' => 'inner-'.$clone->id]);
    $clone->refresh();
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'nudge', 'scheduleDeadline');
    $sent = new ArrayObject;
    $bus->shouldReceive('publishOrder')->andReturnUsing(function (int $node, SignedExecutorOrder $order, Closure $claim) use ($sent): void {
        $claim();
        $sent[] = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);

    return [$operation, static fn (array $lines): array => destroyAnswer(app(Engine::class), $operation, $lines), static fn (): array => $sent->getArrayCopy()];
}

/** The read of a running clone with its inner volume attached, as the expanded read answers it. */
function listedRead(Instance $clone): array
{
    return ['status' => 'output', 'stdout' => destroyRead(['disks' => [['key' => 'root', 'pool' => 'orbit-instances', 'source' => null, 'path' => '/', 'origin' => 'instance'],
        ['key' => 'inner-pool', 'pool' => 'orbit-instances', 'source' => 'inner-'.$clone->id, 'path' => '/srv/inner-pool', 'origin' => 'instance']]])];
}

/** An owned rule in the exact form's shape, as `ufw.rule.list` answers it. */
function listedRule(Instance $clone, string $suffix, string $port): array
{
    return ['action' => 'allow', 'route' => true, 'interface_in' => 'wg0', 'interface_out' => 'orbitinst0', 'source' => 'any', 'destination' => '10.253.0.12',
        'port' => $port, 'protocol' => 'tcp', 'comment' => "orbit:instance-{$clone->id}-{$suffix}"];
}

it('refuses a list it cannot delete before the first change: no stop, detach, delete or other change is sent, and the container stays', function (string $step, Closure $lists, array $answered): void {
    $clone = destroyClone(destroyDefault());
    [$operation, $answer, $sent] = listedDestroy($clone);

    $steps = $answer(['read' => listedRead($clone), ...$lists($clone)]);
    $status = static fn (string $name): ?string => OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $name)->value('status');

    expect($steps)->toBe($answered)
        // Only the read and the lists reached the Node: each is read-only.
        ->and(array_values(array_unique(array_column($sent(), 'action'))))->each->toBeIn(['incus.instance.read', 'incus.volume.list', 'ufw.rule.list'])
        ->and($status($step))->toBe('failed')
        ->and(array_map($status, ['stop', 'guard', 'detach-0', 'delete', 'inner', 'spare-0', 'acl', 'rule-0', 'discard', 'file-power']))->toBe(array_fill(0, 10, 'pending'))
        // Main's answer, code and failed step stay: a refusal of the removal's own checks.
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('instance.removal_incomplete')
        ->and($operation->failed_step)->toBe('Delete the container')
        ->and($operation->result)->toMatchArray(['removed' => false, 'failed_step' => 'Delete the container', 'error_code' => 'instance.removal_incomplete'])
        ->and($operation->lock_key)->toBeNull()
        ->and($clone->fresh()?->status)->toBe(InstanceState::Removing)->and($clone->runtime()->exists())->toBeTrue();
})->with([
    // Instance 2243's live refusal (Op 38634), now before the stop: a legacy task-VM deny rule the list cannot address.
    'an unaddressable owned rule' => ['ruleplan', static fn (Instance $clone): array => ['rules' => ['status' => 'output', 'stdout' => json_encode(['rules' => [
        listedRule($clone, 't3', '3773'), ['unaddressable' => true, 'comment' => "orbit:instance-{$clone->id}-t3-task-vms"]]])]], ['read', 'volumes', 'rules']],
    'more rules than the slots' => ['ruleplan', static fn (Instance $clone): array => ['rules' => ['status' => 'output', 'stdout' => json_encode(['rules' => array_map(
        static fn (int $i): array => listedRule($clone, "port-{$i}", (string) (4000 + $i)), range(0, 16))])]], ['read', 'volumes', 'rules']],
    // The spares are checked before the rules are read.
    'more spares than the slots' => ['plan', static fn (Instance $clone): array => ['volumes' => ['status' => 'output', 'stdout' => json_encode(['volumes' => array_map(
        static fn (int $i): array => ['type' => 'custom', 'name' => "spare-inner-{$clone->id}-seed-ab1{$i}"], range(0, 4))])]], ['read', 'volumes']],
]);

it('removes everything in main\'s order, each spare and rule deletion sending what the lists before the stop answered', function (): void {
    $clone = destroyClone(destroyDefault());
    [$operation, $answer, $sent] = listedDestroy($clone);
    $spares = ["spare-inner-{$clone->id}-seed-ab12", "spare-inner-{$clone->id}-cd34"];
    $rules = [listedRule($clone, 't3', '3773'), listedRule($clone, 'websocket', '6001')];

    $answered = $answer(['read' => listedRead($clone),
        'volumes' => ['status' => 'output', 'stdout' => json_encode(['volumes' => [...array_map(static fn (string $name): array => ['type' => 'custom', 'name' => $name], $spares),
            ['type' => 'custom', 'name' => "spare-inner-{$clone->id}-other"]]])],
        'rules' => ['status' => 'output', 'stdout' => json_encode(['rules' => $rules])]]);
    $orders = array_column(array_map(static fn (array $order): array => ['step' => explode(':', $order['operation'])[1], 'order' => $order], $sent()), 'order', 'step');
    $after = OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('after', 'name');

    // The lists first; then main's changes in main's order: stop, detach, delete, the inner volume, its builder and spares, the ACL,
    // the read-back, the rules, the freeze state and the files.
    expect($answered)->toBe(['read', 'volumes', 'rules', 'stop', 'detach-0', 'delete', 'inner', 'build', 'spare-0', 'spare-1', 'acl', 'relist', 'rule-0', 'rule-1',
        'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base', 'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)->and($operation->result)->toBe(['removed' => true])->and($clone->fresh())->toBeNull()
        // Each deletion keeps its place in the chain and reads the early list: no list is read again after the stop.
        ->and($after['spare-0'])->toBe(['build'])->and($after['rule-0'])->toBe(['verify'])->and($after['stop'])->toBe(['ruleplan'])
        ->and(array_count_values(array_column($sent(), 'action'))['ufw.rule.list'])->toBe(1)
        ->and($orders['spare-0']['input']['name'])->toBe($spares[0])->and($orders['spare-1']['input']['name'])->toBe($spares[1])
        ->and($orders['rule-0']['input'])->toBe([...$rules[0], 'ensure' => 'absent'])->and($orders['rule-1']['input'])->toBe([...$rules[1], 'ensure' => 'absent']);
});

it('keeps the bound order of a removal bound before the lists moved, so one past the old list positions ends as it would have', function (string $at): void {
    $clone = destroyClone(destroyDefault());
    [$operation, $answer, $sent] = listedDestroy($clone);
    // main's order before this release: the spares listed after the delete, the rules after the read-back.
    $old = ['read', 'check', 'stop', 'guard', 'detach-0', 'detach-1', 'detach-2', 'detach-3', 'delete', 'volumes', 'plan', 'inner', 'build', 'spare-0', 'spare-1',
        'spare-2', 'spare-3', 'acl', 'relist', 'verify', 'rules', 'ruleplan', 'rule-0'];
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id);
    expect((clone $rows)->pluck('name')->sort()->values()->all())->toBe(collect([...$old, ...array_map(static fn (int $i): string => "rule-{$i}", range(1, 15)),
        'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base', 'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'])->sort()->values()->all());
    foreach (array_slice($old, 1) as $i => $name) {
        (clone $rows)->where('name', $name)->update(['after' => json_encode([$old[$i]])]);
    }
    $rule = listedRule($clone, 't3', '3773');
    $lines = ['read' => listedRead($clone), 'volumes' => ['status' => 'output', 'stdout' => json_encode(['volumes' => [['type' => 'custom', 'name' => "spare-inner-{$clone->id}-ab12"]]])],
        'rules' => ['status' => 'output', 'stdout' => json_encode(['rules' => [$rule]])]];
    if ($at === 'past the delete') {
        // The old release ran the read, the stop and the delete: the run goes on from its bound steps.
        $now = Engine::nowMs();
        (clone $rows)->whereIn('name', ['read', 'check', 'stop', 'guard', 'detach-0', 'delete'])->update(['status' => 'done', 'sends' => 1, 'first_sent_ms' => $now - 9_000,
            'first_order_expires_ms' => $now + 60_000, 'done_ms' => $now - 1_000]);
        (clone $rows)->where('name', 'read')->update(['output' => $lines['read']['stdout']]);
        (clone $rows)->whereIn('name', ['detach-1', 'detach-2', 'detach-3'])->update(['status' => 'done', 'output' => 'not needed', 'done_ms' => $now - 1_000]);
    }

    $answered = $answer($lines);

    expect($answered)->toBe([...($at === 'past the delete' ? [] : ['read', 'stop', 'detach-0', 'delete']), 'volumes', 'inner', 'build', 'spare-0', 'acl', 'relist',
        'rules', 'rule-0', 'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base', 'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)->and($clone->fresh())->toBeNull()
        ->and(array_values(array_filter($sent(), static fn (array $order): bool => $order['operation'] === $operation->id.':rule-0'))[0]['input'])->toBe([...$rule, 'ensure' => 'absent']);
})->with(['before its stop', 'past the delete']);

it('binds the admitted Rust owner with the removal steps and settles through the stock projection', function (): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart')->once();

    $operation = signedDestroy($clone);
    $operation->update(['input' => [...$operation->input, 'rust_destroy' => RustInstanceDestroy::Plan]]);
    app(StartSwampRun::class)->start($operation);

    $operation->refresh();
    expect(RustInstanceDestroy::owns($operation))->toBeTrue()
        ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id))
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->pluck('name')->all())->toBe(DestroyRemovalSteps);

    // A redelivery can finish the saved Rust outcome without calling the worker a second time.
    OperationEngineStep::query()->where('operation_id', $operation->id)->update(['status' => 'done']);
    $operation->update(['state' => [...$operation->state, 'engine' => [...$operation->state['engine'], 'finished_ms' => Engine::nowMs()]]]);
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toMatchArray(['removed' => true])
        ->and(Instance::query()->find($clone->id))->toBeNull();
});

it('projects cancellation of a Rust-prepared nested removal through the stock projector', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = signedDestroy($clone);
    $input = $operation->input;
    $input['container_destroy']['inner_volume'] = 'inner-'.$clone->id;
    $input['container_destroy']['ci_hold'] = true;
    $input['rust_destroy'] = RustInstanceDestroy::Plan;
    $operation->update(['input' => $input]);

    expect(RustInstanceDestroy::binds($operation))->toBeFalse()
        ->and(RustInstanceDestroy::owns($operation))->toBeFalse();

    $now = Engine::nowMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [
        'swamp_run_id' => EngineRun::runIdOf($operation->id),
        'engine' => ['owner' => 'rust', 'plan' => RustInstanceDestroy::Plan, 'started_ms' => $now, 'finished_ms' => $now],
    ]])->save();
    OperationEngineStep::query()->create([
        'operation_id' => $operation->id, 'name' => 'read', 'node_id' => $clone->node_id,
        'action' => 'incus.instance.read', 'target' => (string) $clone->node_id,
        'after' => [], 'status' => 'pending', 'sends' => 0, 'budget_ms' => 600_000, 'resend_ms' => 15_000,
    ]);

    expect(RustInstanceDestroy::owns($operation))->toBeTrue();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and($clone->fresh())->not->toBeNull();
});

it('fails a never-published removal step bound on the deleted instance.destroy action, so a retry runs the composed steps', function (string $status): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn(DestroyActions);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    $bus->shouldReceive('publishStart', 'nudge', 'scheduleDeadline', 'publishOrder');
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    // An Operation bound before this release has main's one step.
    OperationEngineStep::query()->where('operation_id', $operation->id)->delete();
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'remove', 'node_id' => $clone->node_id, 'action' => 'instance.destroy',
        'target' => (string) $clone->id, 'after' => [], 'budget_ms' => 600_000, 'resend_ms' => 15_000, 'status' => $status,
        'first_order_expires_ms' => $status === 'sent' ? now()->getTimestampMs() + 5_000 : null]);
    $engine = app(Engine::class);
    $engine->onReceipt(['node' => $clone->node_id, 'line' => ['operation' => $operation->id.':remove', 'action' => 'instance.destroy', 'target' => (string) $clone->id, 'status' => 'done']]);
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('instance.removal_incomplete')
        ->and($operation->failed_step)->toBe('Delete the container')->and($operation->lock_key)->toBeNull()
        ->and($clone->refresh()->status)->toBe(InstanceState::Removing)->and($clone->runtime()->exists())->toBeTrue();
})->with(['pending']);

it('removes at once on a retry whose earlier run withdrew the Route', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $input = $operation->input;
    $input['route_withdrawn'] = true;
    $operation->input = $input;

    expect(array_map(static fn ($step): string => $step->name, app(InstanceDestroyEngineFlow::class)->steps($operation)))->toBe(DestroyRemovalSteps);
});

it('leaves a Route-owning removal the engine cannot reproduce to Swamp', function (string $case): void {
    $clone = destroyClone(destroyDefault());
    $bus = destroyBus();
    $bus->shouldReceive('nodeActions')->andReturn($case === 'a Node without the host primitives' ? [...DestroyActions, 'route.withdraw_site', 'dns.publish_records'] : DestroyRoutePrimitives);
    $bus->shouldReceive('nodeFeatures')->andReturn(DestroyFeatures);
    destroyRouteRoles($clone);
    if (in_array($case, ['a serving Node whose app-dev role is not active', 'a DNS Node whose vpn role is not active'], true)) {
        $clone->node->roles()->where('role', $case === 'a DNS Node whose vpn role is not active' ? 'vpn' : 'app-dev')->update(['status' => 'removing']);
    }
    $operation = routeOwningDestroy($clone, $case === 'a PHP version whose pool empties' ? [$clone->node_id => ['pool_removed' => true]] : []);

    $input = $operation->input;
    match ($case) {
        'no rendered after-state' => $input['route_engine'] = [],
        'no captured file digests' => $input['route_guards'] = [],
        'a LAN rule' => data_set($input, 'native_destroy.route_mutations.forward.retire_lan', [['node_id' => 3, 'rules' => [['port' => 80, 'ensure' => 'absent']]]]),
        'the Ingress edge' => data_set($input, 'native_destroy.route_mutations.forward.retire_ingress', [['node_id' => 6, 'rules' => [['port' => 443, 'ensure' => 'absent']]]]),
        'an order over the signer\'s limit' => data_set($input, 'native_destroy.route_mutations.restore.routes', array_map(static fn (int $i): array => ['route_id' => 42,
            'domain' => "feature-{$i}-".str_repeat('x', 40).'.outside.test', 'node_ids' => [$clone->node_id]], range(1, 60))),
        'a DNS Node the removal does not hold' => $input['route_engine_hold'] = ['publications' => []],
        'a Route served by another Node' => $input['route_engine'][$clone->node_id + 100] = ['caddy' => ['from_sha256' => hash('sha256', "a\n"), 'content' => "b\n"]],
        default => null,
    };
    $operation->input = $input;
    if ($case === 'a removal promoted after waiting for its Nodes') {
        $operation->state = [...($operation->state ?? []), 'hold_nodes' => [$clone->node_id]];
    }

    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
})->with(['no rendered after-state', 'no captured file digests', 'a LAN rule', 'the Ingress edge', 'a PHP version whose pool empties', 'a Node without the host primitives', 'an order over the signer\'s limit',
    'a DNS Node the removal does not hold', 'a Route served by another Node', 'a removal promoted after waiting for its Nodes',
    'a serving Node whose app-dev role is not active', 'a DNS Node whose vpn role is not active']);

it('records the withdrawal and frees the held Route Nodes at the release step, and reports a release only when a hold was freed', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $operation->save();
    DB::table('route_publication_holds')->insert(['operation_id' => $operation->id, 'node_id' => $clone->node_id]);
    $release = fn (): array => json_decode(app(InstanceDestroyEngineFlow::class)->local($operation, 'release', new EngineRun($operation->id, [], 0, null)), true);

    expect($release())->toBe(['route_hold_released' => true, 'http_status' => '200'])
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->route_withdrawn_at)->not->toBeNull()
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeFalse()
        ->and($release())->toBe(['route_hold_released' => false, 'http_status' => '000']);
});

it('keeps the Rust withdrawal barrier and its release result durable together', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $input = $operation->input;
    $input['route_engine'][$clone->node_id]['pools'] = [];
    $input['rust_destroy'] = RustInstanceDestroy::Plan;
    $operation->forceFill(['status' => 'running', 'input' => $input,
        'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'plan' => RustInstanceDestroy::Plan, 'started_ms' => Engine::nowMs(),
            'withdrawal_requested' => 'release',
        ]],
    ])->save();
    foreach (['sibling-'.$clone->node_id, 'release'] as $name) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => 0,
            'action' => $name === 'release' ? 'route.release' : 'route.probe', 'target' => 'gateway',
            'after' => $name === 'release' ? ['sibling-'.$clone->node_id] : [], 'status' => 'pending', 'sends' => 0,
            'budget_ms' => 30_000, 'resend_ms' => 10_000]);
    }
    DB::table('route_publication_holds')->insert(['operation_id' => $operation->id, 'node_id' => $clone->node_id]);
    $bridge = app(RustInstanceDestroy::class);

    expect($bridge->resolveWithdrawal($operation->id))->toBeFalse()
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeTrue();

    OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'sibling-'.$clone->node_id)->update(['status' => 'done']);
    expect($bridge->resolveWithdrawal($operation->id))->toBeTrue()
        ->and($bridge->resolveWithdrawal($operation->id))->toBeFalse()
        ->and(json_decode(data_get($operation->refresh()->state, 'engine.withdrawal_work.output'), true))->toBe(['route_hold_released' => true, 'http_status' => '200'])
        ->and(InstanceRemoval::query()->findOrFail($input['removal_id'])->route_withdrawn_at)->not->toBeNull()
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeFalse();
});

it('projects a failed withdrawal step as the Swamp run\'s Route withdrawal failure', function (string $name): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id)]])->save();
    // The guard's refusal as the engine records it: its code and its message.
    $failed = (new OperationEngineStep)->forceFill(['name' => str_replace('<node>', (string) $clone->node_id, $name), 'node_id' => $clone->node_id, 'status' => 'failed', 'error_code' => 'owned_revision_conflict',
        'error_detail' => "The Caddyfile on Node {$clone->node_id} changed outside this Route."]);

    app(DevelopmentInstanceDestroyProjection::class)->applyEngine($operation, new EngineRun($operation->id, [$failed->name => $failed], 1_800_000_000_000, 1_800_000_001_000));

    $operation->refresh();
    expect($operation->error_code)->toBe('route.withdrawal_failed')
        ->and($operation->result)->toMatchArray(['failed_step' => 'Withdraw the Route', 'withdrawal_error_code' => 'owned_revision_conflict'])
        ->and(OperationData::fromModel($operation)->error['detail'])->toBe("The Caddyfile on Node {$clone->node_id} changed outside this Route.")
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->failed_step)->toBe(InstanceRemovalStep::RouteTargetClear)
        ->and(Instance::query()->find($clone->id))->not->toBeNull();
})->with(['withdraw-<node>', 'dnsread-0-records', 'dns-0', 'guard-<node>', 'pools-<node>', 'leafhome-<node>-0', 'sibling-<node>']);

it('projects a failed withdrawal primitive under main\'s public code, and keeps the primitive\'s detail', function (string $name, string $code, string $main): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id)]])->save();
    $failed = (new OperationEngineStep)->forceFill(['name' => str_replace('<node>', (string) $clone->node_id, $name), 'node_id' => $clone->node_id,
        'status' => 'failed', 'error_code' => $code, 'error_detail' => 'dnsmasq: bad line 3']);

    app(DevelopmentInstanceDestroyProjection::class)->applyEngine($operation, new EngineRun($operation->id, [$failed->name => $failed], 1_800_000_000_000, 1_800_000_001_000));

    expect($operation->refresh()->error_code)->toBe('route.withdrawal_failed')
        ->and($operation->result)->toMatchArray(['failed_step' => 'Withdraw the Route', 'withdrawal_error_code' => $main]);
})->with([
    'dnsmasq test' => ['dns-0', 'config.validate_failed', 'dns.check_failed'],
    'DNS restart' => ['dns-0', 'config.load_failed', 'dns.restart_failed'],
    'DNS write' => ['dns-0', 'config.write_failed', 'dns.write_failed'],
    'DNS read' => ['dnsread-0-catalog', 'file.read_failed', 'dns.write_failed'],
    'pool test' => ['pools-<node>', 'config.validate_failed', 'route.pool_failed'],
    'pool reload' => ['pools-<node>', 'config.load_failed', 'route.pool_failed'],
    'Caddy read-back' => ['poll-<node>', 'http.probe_unmet', 'route.withdraw_unverified'],
    'Caddy validation' => ['withdraw-<node>', 'config.validate_failed', 'route.withdraw_failed'],
    'Caddyfile busy' => ['withdraw-<node>', 'config.recovery_pending', 'caddy.publish_busy'],
    'leaf removal' => ['leafhome-<node>-0', 'file.ensure_failed', 'route.withdraw_failed'],
    'account read' => ['account-<node>', 'account.read_failed', 'route.withdraw_failed'],
    'guard conflict' => ['guard-<node>', 'owned_revision_conflict', 'owned_revision_conflict'],
    'Caddyfile lock busy' => ['withdraw-<node>', 'host.lock_busy', 'caddy.publish_busy'],
    'DNS lock busy' => ['dns-0', 'host.lock_busy', 'dns.publish_busy'],
    'pool lock invalid' => ['pools-<node>', 'host.lock_invalid', 'route.publish_lock_invalid'],
    'Caddyfile restore lock failed' => ['caddyback-<node>', 'host.lock_failed', 'route.publish_lock_failed'],
    'absent account' => ['identity-<node>', 'account.absent', 'route.withdraw_failed'],
]);

it('renders the whole after-state of a Route-owning clone at admission, without its Route, for the engine', function (): void {
    $clone = destroyClone(destroyDefault());
    $clone->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => 'feature.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    destroyBus()->shouldReceive('nodeActions', 'nodeFeatures')->andReturn([]);
    $operation = signedDestroy($clone);
    $row = $operation->input['route_engine'][$clone->node_id] ?? null;

    expect($row)->toBeArray()
        ->and($row['caddy']['content'])->not->toContain('feature.outside.test')
        ->and($row['dns']['records']['content'])->not->toContain('feature.outside.test')
        ->and(array_map(static fn ($step): string => $step->name, app(InstanceDestroyEngineFlow::class)->steps($operation)))
        ->toBe([...array_slice(DestroyRemovalSteps, 0, 4), "account-{$clone->node_id}", "identity-{$clone->node_id}", 'dnsread-0-records', 'dnsunlink-0-records', 'dnsread-0-catalog', 'dnsunlink-0-catalog', 'dns-0',
            "caddyread-{$clone->node_id}", "guard-{$clone->node_id}", "caddyunlink-{$clone->node_id}", "withdraw-{$clone->node_id}", "poll-{$clone->node_id}",
            "leaf-{$clone->node_id}-0", "leafhome-{$clone->node_id}-0", "sibling-{$clone->node_id}", 'release', ...array_slice(DestroyRemovalSteps, 4)])
        // The admission captured the digests of the files it rendered from, so the guards hold the live render.
        ->and($operation->input['route_guards'][$clone->node_id]['caddy'])->toBe($row['caddy']['from_sha256'])
        ->and($operation->input['route_guards'][$clone->node_id]['records'])->toBe($row['dns']['records']['from_sha256']);
});

it('keeps the release outcome and the container\'s own failure when the removal fails after a withdrawal', function (bool $released): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id)]])->save();
    $release = (new OperationEngineStep)->forceFill(['name' => 'release', 'node_id' => 0, 'status' => 'done',
        'output' => json_encode(['route_hold_released' => $released, 'http_status' => $released ? '200' : '000'])]);
    $stop = (new OperationEngineStep)->forceFill(['name' => 'stop', 'node_id' => $clone->node_id, 'status' => 'failed', 'error_code' => 'incus.operation_failed']);

    app(DevelopmentInstanceDestroyProjection::class)->applyEngine($operation, new EngineRun($operation->id, ['release' => $release, 'stop' => $stop], 1_800_000_000_000, 1_800_000_001_000));

    expect($operation->refresh()->result)->toMatchArray(['failed_step' => 'Stop the container', 'error_code' => 'instance.removal_incomplete',
        'route_hold_released' => $released, 'route_hold_release_status' => $released ? 200 : 0])
        ->and($operation->result)->not->toHaveKey('withdrawal_error_code');
})->with(['released' => true, 'refused' => false]);

it('withdraws a Route-owning clone through the engine, keeps it fenced across a lost withdrawal receipt, and removes it once', function (): void {
    $clone = destroyClone(destroyDefault());
    $clone->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => 'feature.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $node = $clone->node_id;
    $sent = [];
    destroyOrderBus(function (string $subject, mixed $payload) use ($node, &$sent): object {
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry(DestroyRoutePrimitives);
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            return (object) [];
        }
        if ($subject === "orbit.node.{$node}.orders" && $payload instanceof Payload) {
            $sent[] = json_decode((string) base64_decode(explode('.', $payload->body)[0], true), true, flags: JSON_THROW_ON_ERROR);
        }

        return new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $guard = $operation->input['route_guards'][$node];
    $receipt = static fn (array $order, array $result): array => ['node' => $node, 'line' => ['action' => $order['action'], 'target' => $order['target'],
        'operation' => $order['operation'], ...$result]];
    // Each primitive answers as the Node would: the clone runs with no owned rule, a read finds the file the Gateway rendered from,
    // the account resolves.
    $answer = static fn (array $order): array => match ($order['action']) {
        'incus.instance.read' => ['status' => 'output', 'stdout' => destroyRead()],
        'ufw.rule.list' => ['status' => 'output', 'stdout' => '{"rules":[]}'],
        'file.read' => ['status' => 'output', 'stdout' => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => match ($order['input']['path']) {
            '/etc/caddy/Caddyfile' => $guard['caddy'], '/etc/dnsmasq.d/orbit-records.conf' => $guard['records'], default => $guard['catalog_file'],
        }], JSON_THROW_ON_ERROR)],
        'account.read' => ['status' => 'output', 'stdout' => json_encode(['state' => 'present', 'user' => 'orbit', 'uid' => 1000, 'gid' => 1001, 'group' => 'staff', 'home' => '/home/orbit'], JSON_THROW_ON_ERROR)],
        default => ['status' => 'applied', 'changes' => 1],
    };
    $step = static fn (string $name): string => $operation->id.':'.$name;
    $answered = [];
    $drive = function (string $until) use (&$sent, &$answered, $engine, $receipt, $answer, $step): void {
        while (($order = array_values(array_filter($sent, static fn (array $order): bool => ! in_array($order['operation'], $answered, true)))[0] ?? null) !== null
            && $order['operation'] !== $step($until)) {
            $answered[] = $order['operation'];
            $engine->onReceipt($receipt($order, $answer($order)));
        }
    };

    $drive("withdraw-{$node}");
    // The container's read and its rule list come first, so a refused list would send no write of the destroy.
    expect(array_column($sent, 'operation'))->toBe(array_map($step, ['read', 'rules', "account-{$node}", 'dnsread-0-records', 'dnsread-0-catalog', 'dns-0', "caddyread-{$node}", "withdraw-{$node}"]))
        ->and(array_column($sent, 'action', 'operation')[$step('dns-0')])->toBe('config.apply')
        ->and(array_column($sent, 'input', 'operation')[$step('dns-0')]['files'][0]['from_sha256'])->toBe($guard['records']);

    // The withdrawal's receipt is lost: the deadline sends the same step again, and the Instance stays fenced meanwhile.
    $this->travel(31)->seconds();
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $withdrawals = array_values(array_filter($sent, static fn (array $order): bool => $order['operation'] === $step("withdraw-{$node}")));
    expect($withdrawals)->toHaveCount(2)->and($withdrawals[1]['nonce'])->not->toBe($withdrawals[0]['nonce'])
        ->and($withdrawals[1]['input'])->toBe($withdrawals[0]['input'])
        ->and($operation->refresh()->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id))
        ->and(array_column($sent, 'action'))->not->toContain('instance.destroy');

    // A content failure comes before the executor enters its journal: the other send may still act, so the step stays fenced.
    $engine->onReceipt($receipt($withdrawals[0], ['status' => 'failed', 'code' => 'blob.fetch_failed']));
    expect($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id))
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', "withdraw-{$node}")->value('status'))->toBe('sent');

    // The Node's journal answers the second send with the stored result of the one execution.
    $answered[] = $step("withdraw-{$node}");
    $engine->onReceipt($receipt($withdrawals[1], ['status' => 'refused', 'reason' => 'replayed_nonce',
        'first' => ['action' => 'config.apply', 'target' => (string) $node, 'operation' => $step("withdraw-{$node}"), 'status' => 'applied', 'changes' => 3, 'repeat' => true]]));
    $drive('stop');
    $stop = array_values(array_filter($sent, static fn (array $order): bool => $order['operation'] === $step('stop')));
    expect($stop)->toHaveCount(1)
        ->and(array_values(array_filter($sent, static fn (array $order): bool => $order['action'] === 'incus.instance.read')))->toHaveCount(1)
        ->and(array_column($sent, 'operation'))->toContain($step("poll-{$node}"), $step("leaf-{$node}-0"), $step("leafhome-{$node}-0"))
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->route_withdrawn_at)->not->toBeNull()
        // The Route Nodes are free once withdrawn; the Instance stays fenced by its own lock until the removal's receipt.
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeFalse()
        ->and($operation->refresh()->lock_key)->toBe(OperationStore::lockKey('instance', $clone->id));

    destroyAnswer($engine, $operation);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toMatchArray(['removed' => true, 'route_hold_released' => true])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', "withdraw-{$node}")->value('sends'))->toBe(2);
});

it('refuses an unaddressable owned rule of a Route-owning clone before any write of the destroy, so the Route stays published', function (): void {
    $clone = destroyClone(destroyDefault());
    $clone->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => 'feature.outside.test',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $node = $clone->node_id;
    $sent = [];
    destroyOrderBus(function (string $subject, mixed $payload) use ($node, &$sent): object {
        if (str_starts_with($subject, '$JS.API.DIRECT.GET.KV_NODES.')) {
            return destroyNodeEntry(DestroyRoutePrimitives);
        }
        if (str_starts_with($subject, '$JS.API.CONSUMER.CREATE.ORDERS.')) {
            return (object) [];
        }
        if ($subject === "orbit.node.{$node}.orders" && $payload instanceof Payload) {
            $sent[] = json_decode((string) base64_decode(explode('.', $payload->body)[0], true), true, flags: JSON_THROW_ON_ERROR);
        }

        return new Payload('{"seq":1}');
    });
    $operation = signedDestroy($clone);
    app(StartSwampRun::class)->start($operation);
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id);
    expect((clone $rows)->where('name', "withdraw-{$node}")->exists())->toBeTrue();

    // Instance 2243's legacy task-VM deny rule (Op 38634), which the list answers as unaddressable.
    $answered = destroyAnswer(app(Engine::class), $operation, ['rules' => ['status' => 'output', 'stdout' => json_encode(['rules' => [
        ['unaddressable' => true, 'comment' => "orbit:instance-{$clone->id}-t3-task-vms"]]])]]);

    expect($answered)->toBe(['read', 'rules'])->and(array_column($sent, 'action'))->toBe(['incus.instance.read', 'ufw.rule.list'])
        ->and((clone $rows)->where('name', 'ruleplan')->value('status'))->toBe('failed')
        // No withdrawal step, write or read, and no change of the container was sent.
        ->and((clone $rows)->whereNotIn('name', ['read', 'check', 'rules', 'ruleplan'])->whereNotNull('first_sent_ms')->count())->toBe(0)
        ->and((clone $rows)->whereIn('name', ['dns-0', "withdraw-{$node}", 'release', 'stop', 'delete'])->pluck('status')->unique()->all())->toBe(['pending'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('instance.removal_incomplete')
        ->and($operation->failed_step)->toBe('Delete the container')->and($operation->result)->not->toHaveKey('withdrawal_error_code')
        // The Node's DNS and Caddy files were never written. The record is as the admission left it, for every engine and Swamp:
        // retiring and not yet withdrawn, so a retry withdraws it and a restore can put it back.
        ->and($route->fresh()?->status)->toBe(RouteStatus::Retiring)
        ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->route_withdrawn_at)->toBeNull()
        ->and($clone->fresh()?->status)->toBe(InstanceState::Removing);
});

/** A clone of `$default` named `$name` that owns the private Route `$domain` on its Node. */
function routeOwningClone(Instance $default, string $name, string $domain): Instance
{
    $clone = Instance::query()->create(['project_id' => $default->project_id, 'node_id' => $default->node_id, 'name' => $name,
        'status' => InstanceState::Active, 'branch' => $name, 'starting_commit' => str_repeat('c', 40), 'source_layout' => 'checkout', 'checkout_path' => '/tmp/'.$name, 'first_setup_pending' => false]);
    $clone->update(['checkout_path' => InstanceContainer::workspaceOnNode($clone)]);
    app(InstanceContainer::class)->reserve($clone, $default->node, $default);
    $route = Route::query()->create(['kind' => 'app', 'node_id' => $clone->node_id, 'project_id' => $clone->project_id, 'domain' => $domain,
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $clone->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);

    return $clone->refresh();
}

it('takes the Route Nodes alone for an engine withdrawal, so a second removal on the Node waits instead of sharing them', function (): void {
    $default = destroyDefault();
    $default->node->roles()->create(['role' => 'vpn', 'status' => 'active']);
    destroyBus()->shouldReceive('nodeActions', 'nodeFeatures')->andReturn([]);
    $first = signedDestroy(routeOwningClone($default, 'first', 'first.outside.test'));
    $second = signedDestroy(routeOwningClone($default, 'second', 'second.outside.test'));

    expect($first->input['route_engine'])->not->toBe([])
        ->and(DB::table('route_publication_holds')->where('operation_id', $first->id)->pluck('node_id')->all())->toContain($default->node_id)
        ->and(DB::table('route_withdrawal_holds')->where('operation_id', $first->id)->exists())->toBeFalse()
        ->and($second->refresh()->status)->toBe(OperationStatus::Waiting);
});

it('leaves a removal that shares its Route Nodes to Swamp', function (): void {
    $clone = destroyClone(destroyDefault());
    destroyBus();
    $operation = routeOwningDestroy($clone);
    DB::table('route_withdrawal_holds')->insert(['operation_id' => $operation->id, 'node_id' => $clone->node_id]);

    expect(fn () => app(InstanceDestroyEngineFlow::class)->steps($operation))->toThrow(EngineUnsupported::class);
});
