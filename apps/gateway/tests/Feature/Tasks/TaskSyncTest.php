<?php

declare(strict_types=1);

use App\Actions\Instances\StartInstanceDestroyAction;
use App\Actions\Operations\CancelOperationAction;
use App\Actions\Tasks\StartTaskSyncAction;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\InstanceSourceLayout;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskSyncEngineFlow;
use App\Domain\Tasks\TaskSyncProjection;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Task;
use App\Support\ValidatedData;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;
use Tests\Support\WorkflowStartIntents;

uses(LazilyRefreshDatabase::class);

function syncOperation(): Operation
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'tvm-1', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.137', 'public_ssh_port' => 22,
        'wireguard_ip' => '10.44.0.137', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));

    return Operation::query()->create(['kind' => OperationKinds::TasksSync, 'target_type' => 'task_group', 'target_id' => 1, 'node_id' => $node->id, 'status' => OperationStatus::Running,
        'state' => ['swamp_run_id' => '6b69badf-4f06-4f2e-82d7-21b62c1f587a'],
        'input' => ['group_id' => 1, 'workspace' => ['repository' => 'https://github.com/hardimpactdev/orbit.git', 'default_branch' => 'main', 'branch' => 'task-1']]]);
}

it('fails with the step that failed and leaves the commits out', function (): void {
    $projected = app(TaskSyncProjection::class)->apply(syncOperation(), [
        'run_id' => '6b69badf-4f06-4f2e-82d7-21b62c1f587a', 'status' => 'failed', 'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => ['Bring in the base' => ['status' => 'failed']], 'summary' => ['status' => 'failed', 'failed_steps' => ['Bring in the base']]],
        'failure' => ['failed_step' => 'Bring in the base', 'detail' => 'exec failed', 'stderr_recorded' => true],
    ]);

    expect($projected->status)->toBe(OperationStatus::Failed)
        ->and($projected->error_code)->toBe('tasks.sync_failed')
        ->and($projected->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Bring in the base']);
});

/**
 * A task copy of a Project whose default is a container: the default Instance with its runtime, and the group's copy cloned from it,
 * running, with its start commit. No task VM.
 *
 * @return array{Task, Instance, Instance}
 */
function syncCopyWorld(string $power = 'running', bool $source = true): array
{
    SwampNodeFixture::ensure();
    Queue::fake([StartAdmittedSwampRun::class]);
    app(TaskExtensionState::class)->enable();
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'work', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.71', 'public_ssh_port' => 22,
        'wireguard_ip' => '10.44.0.71', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $node->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
    $project = Project::query()->create(['name' => 'Trial', 'slug' => 'trial', 'repository_url' => 'git@github.com:example/trial.git', 'default_branch' => 'main']);
    $default = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'checkout_path' => '/var/lib/incus/rootfs/default/srv/workspace',
        'status' => InstanceState::Active, 'branch' => 'main']);
    InstanceRuntime::query()->create(['node_id' => $node->id, 'power_state' => 'running', 'runtime_version' => 'test', 'agent_version' => 'test', 'instance_id' => $default->id,
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$default->id, 'bridge_address' => '10.253.0.4', 'seed_commit' => str_repeat('a', 40)]);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Running, 'orchestration' => 'external']);
    $copy = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'task-'.$group->id, 'checkout_path' => '/var/lib/incus/rootfs/task/srv/workspace',
        'status' => InstanceState::Active, 'branch' => 'task-'.$group->id, 'task_workspace_owner_id' => $group->id, 'starting_commit' => str_repeat('a', 40)]);
    InstanceRuntime::query()->create(['node_id' => $node->id, 'power_state' => $power, 'runtime_version' => 'test', 'agent_version' => 'test', 'instance_id' => $copy->id,
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$copy->id, 'bridge_address' => '10.253.0.5', 'clone_source_instance_id' => $source ? $default->id : null]);
    $group->update(['taskable_type' => $copy->getMorphClass(), 'taskable_id' => $copy->id]);

    return [$group->refresh(), $copy, $default];
}

it('admits a task copy sync with its copy intent and no task VM', function (): void {
    [$group, $copy, $default] = syncCopyWorld();

    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);

    $intent = ValidatedData::object(app(TaskSyncProjection::class)->input($operation)['intent']);
    $target = ValidatedData::object($intent['copy']);
    expect($operation->kind)->toBe(OperationKinds::TasksSync)
        ->and($operation->status)->toBe(OperationStatus::Queued)
        ->and($intent)->not->toHaveKey('checkout_path')
        ->and($intent['instance_id'])->toBe($copy->id)
        ->and($intent['node_id'])->toBe($copy->node_id)
        ->and($intent['workspace'])->toBe(['repository' => 'https://github.com/example/trial.git', 'default_branch' => 'main', 'branch' => 'task-'.$group->id])
        ->and(array_keys($target))->toBe(['runtime', 'branch', 'snapshot_id', 'start', 'mirror', 'source_mirror', 'published', 'approved'])
        ->and([$target['published'], $target['approved']])->toBe([[], ''])
        ->and($target['runtime'])->toBe(['project' => 'orbit-instances', 'name' => 'instance-'.$copy->id])
        ->and($target['branch'])->toBe('task-'.$group->id)
        ->and($target['start'])->toBe(str_repeat('a', 40))
        ->and($target['mirror'])->toBe('/var/lib/orbit/instance-repositories/'.$copy->id.'.git')
        ->and($target['source_mirror'])->toBe('/var/lib/orbit/instance-repositories/'.$default->id.'.git')
        ->and($intent['git_authorization']['vault'])->toBe('orbit-control-inputs')
        ->and($intent['git_authorization']['key'])->toMatch('/\\Atask-sync-token-[a-f0-9-]{36}\\z/')
        ->and(Operation::query()->where('kind', 'task_vm.resume')->count())->toBe(0);
});

it('refuses a task copy sync while a copy turn of the group may still run', function (): void {
    [$group] = syncCopyWorld();
    $turn = Operation::query()->create(['kind' => OperationKinds::TasksCopyTurn, 'target_type' => OperationKinds::TaskGroupTarget, 'target_id' => $group->id,
        'status' => OperationStatus::Succeeded, 'sequence' => 1, 'attempts' => 1, 'input' => [], 'state' => ['swamp_run_id' => '6b69badf-4f06-4f2e-82d7-21b62c1f587a'],
        'result' => ['ended' => false]]);

    expect(fn () => app(StartTaskSyncAction::class)->execute($group, 'test', null))
        ->toThrow(fn (ResourceOperationException $error) => expect([$error->errorCode, $error->details['operation_id'] ?? null])->toBe(['tasks.copy_turn_unended', $turn->id]))
        ->and(Operation::query()->where('kind', OperationKinds::TasksSync)->count())->toBe(0);
});

it('refuses a task copy sync when the copy does not run', function (): void {
    [$group] = syncCopyWorld('stopped');

    expect(fn () => app(StartTaskSyncAction::class)->execute($group, 'test', null))
        ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('tasks.instance_not_running'))
        ->and(Operation::query()->where('kind', OperationKinds::TasksSync)->count())->toBe(0);
});

it('mints the copy read credential as the run starts, and lists its key for cleanup', function (): void {
    [$group] = syncCopyWorld();
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $key = ValidatedData::string($operation->input['git_authorization']['key']);
    $vault = new class implements WebSocketClient
    {
        /** @var list<array{key: string, value: string}> */
        public array $puts = [];

        /** @var list<array<string, mixed>> */
        private array $frames = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void {}

        public function send(array $message): void
        {
            $this->frames[] = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            $frame = end($this->frames);
            $this->puts[] = ['key' => $frame['payload']['key'], 'value' => (string) $frame['payload']['value']];

            return [['id' => $frame['id'], 'type' => $frame['type'], 'payload' => ['data' => [
                'vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    app()->instance(WebSocketClient::class, $vault);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.run_token' => 'run-token']);
    // A Project without GitHub App source access fetches anonymously: the header is empty, but the run still gets its own key.

    $inputs = app(DirectOperation::class)->workflowInputs($operation);

    $patterns = array_column(ValidatedData::object(app(DirectOperation::class)->definition(OperationKinds::TasksSync))['execution_copies'], 'key_pattern');
    expect($vault->puts)->toBe([['key' => $key, 'value' => '']])
        ->and($inputs['intent']['git_authorization'])->toBe(['vault' => 'orbit-control-inputs', 'key' => $key])
        ->and(array_filter($patterns, fn (string $pattern): bool => preg_match('/'.$pattern.'/', $key) === 1))->toHaveCount(1);
});

it('records the base of a task copy from its base phase', function (): void {
    $operation = syncOperation();
    $operation->update(['input' => [...$operation->input, 'copy' => ['branch' => 'task-1']]]);
    $main = str_repeat('c', 40);
    $branch = str_repeat('d', 40);
    $start = str_repeat('a', 40);

    $projected = app(TaskSyncProjection::class)->apply($operation->refresh(), [
        'run_id' => '6b69badf-4f06-4f2e-82d7-21b62c1f587a', 'status' => 'succeeded', 'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => ['Bring in the base' => ['status' => 'succeeded']], 'summary' => ['status' => 'succeeded', 'failed_steps' => []],
            'base' => ['phase' => 'base', 'evidence' => ['default_branch' => 'main', 'default_commit' => $main, 'branch' => 'task-1', 'branch_commit' => $branch,
                'behind_by' => 3, 'start' => $start, 'bundled' => true, 'changed' => true]]],
    ]);

    expect($projected->status)->toBe(OperationStatus::Succeeded)
        ->and($projected->result)->toBe(['default_branch' => 'main', 'default_commit' => $main, 'branch' => 'task-1', 'branch_commit' => $branch,
            'behind_by' => 3, 'start' => $start]);
});

it('admits a copy whose default is gone and names no source mirror; the copy syncs from its own', function (): void {
    [$group] = syncCopyWorld(source: false);

    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);

    expect($operation->input['copy']['source_mirror'])->toBe('')
        ->and($operation->input['copy']['mirror'])->toBe('/var/lib/orbit/instance-repositories/'.$group->taskable_id.'.git');
});

it('refuses a copy sync while the copy is not ready, or after its completion failed', function (bool $failed, string $code): void {
    [$group, $copy] = syncCopyWorld();
    $copy->update(['status' => InstanceState::SourceResolved]);
    if ($failed) {
        Operation::query()->create(['kind' => 'instance.complete', 'target_type' => 'instance', 'target_id' => $copy->id, 'status' => OperationStatus::Failed,
            'sequence' => 1, 'attempts' => 1, 'input' => [], 'error_code' => 'instance.complete_failed', 'result' => ['failed_step' => 'Start the Processes']]);
    }

    expect(fn () => app(StartTaskSyncAction::class)->execute($group->refresh(), 'test', null))
        ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe($code))
        ->and(Operation::query()->where('kind', OperationKinds::TasksSync)->count())->toBe(0);
})->with([
    'a create or completion that still runs' => [false, 'tasks.copy_not_ready'],
    'a failed completion' => [true, 'tasks.copy_completion_failed'],
]);

it('records no base field for a copy run whose base phase left no evidence', function (): void {
    $operation = syncOperation();
    $operation->update(['input' => [...$operation->input, 'copy' => ['branch' => 'task-1']]]);

    $projected = app(TaskSyncProjection::class)->apply($operation->refresh(), [
        'run_id' => '6b69badf-4f06-4f2e-82d7-21b62c1f587a', 'status' => 'succeeded', 'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => [], 'summary' => ['status' => 'succeeded', 'failed_steps' => []]],
    ]);

    expect($projected->status)->toBe(OperationStatus::Succeeded)->and($projected->result)->toBe([]);
});

/**
 * An external group whose workspace sat on a task VM, as the task VM sync admitted it: its Instance owns the workspace on the VM's Node.
 *
 * @return array{Task}
 */
function syncVmWorld(): array
{
    SwampNodeFixture::ensure();
    Queue::fake([StartAdmittedSwampRun::class]);
    app(TaskExtensionState::class)->enable();
    $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => $address, 'public_ssh_port' => 22,
        'wireguard_ip' => $address, 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $guest = $node('tvm-598', '10.44.0.137');
    $project = Project::query()->create(['name' => 'orbit', 'slug' => 'orbit', 'repository_url' => 'https://github.com/hardimpactdev/orbit.git', 'default_branch' => 'main']);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Group', 'brief' => 'Brief', 'orchestration' => 'external', 'status' => TaskGroupStatus::Running]);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $guest->id, 'name' => 'workspace', 'source_layout' => InstanceSourceLayout::Checkout,
        'source_prepare_id' => 'prepare', 'checkout_path' => '/home/orbit/apps/orbit/workspace', 'task_workspace_owner_id' => $group->id, 'status' => InstanceState::Active]);
    $group->update(['taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id]);

    return [$group->refresh()];
}

// The task VM sync is removed with the task VMs (docs/reference/old-paths.md): a group whose workspace sat on a task VM has no task copy.
it('starts operation-task-sync-copy for a task copy and refuses a group whose workspace is on a task VM by name', function (): void {
    [$copyGroup] = syncCopyWorld();
    $copy = app(StartTaskSyncAction::class)->execute($copyGroup, 'test', null);
    [$vmGroup] = syncVmWorld();

    expect(app(DirectOperation::class)->workflowFor($copy))->toBe('operation-task-sync-copy')
        ->and($copy->state['swamp_start']['workflow'])->toBe('operation-task-sync-copy')
        ->and($copy->input)->not->toHaveKey('checkout_path')
        ->and(fn () => app(StartTaskSyncAction::class)->execute($vmGroup, 'test', null))
        ->toThrow(fn (ResourceOperationException $refusal) => expect([$refusal->errorCode, $refusal->getMessage()])->toBe(['tasks.no_workspace', 'The group requires its task copy.']))
        ->and(Operation::query()->where('kind', 'tasks.sync')->where('target_id', $vmGroup->id)->exists())->toBeFalse();
});

it('keeps the workflow that admission recorded, so a copy sync an older Gateway admitted is still searched and settled', function (): void {
    [$group] = syncCopyWorld();
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    // As the Gateway before the copy workflow recorded it: one workflow for every sync, and a lost start confirmation.
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now(), 'error_code' => 'swamp.start_uncertain',
        'state' => [...$operation->state, 'swamp_start' => ['key' => 'operation:'.$operation->id, 'workflow' => 'operation-task-sync']]])->save();
    config(['swamp.read_token' => 'read-token', 'swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem']);
    $socket = new class implements WebSocketClient
    {
        /** @var list<array<string, mixed>> */
        public array $sent = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void {}

        public function send(array $message): void
        {
            $this->sent[] = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            $frame = end($this->sent);

            return [['type' => 'workflow.run.search', 'id' => is_array($frame) ? $frame['id'] : null, 'payload' => ['total' => 0, 'data' => ['results' => []]]]];
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    app()->instance(WebSocketClient::class, $socket);

    expect(app(DirectOperation::class)->workflowFor($operation))->toBe('operation-task-sync');
    // Before, the computed name differed from the recorded one and recovery returned before any search, holding the group lock.
    expect(fn () => app(SwampCommandStep::class)->recoverUnbound($operation))->toThrow(ResourceOperationException::class);

    expect($socket->sent)->toHaveCount(1)
        ->and($socket->sent[0]['type'])->toBe('workflow.run.search')
        ->and($socket->sent[0]['payload']['workflow'])->toBe('operation-task-sync')
        ->and($socket->sent[0]['payload']['tags'])->toBe(['orbit_start_key' => 'operation:'.$operation->id]);
});

it('keeps the Swamp start fixture equal to the inputs a copy sync starts with', function (): void {
    app()->instance(WebSocketClient::class, WorkflowStartIntents::vault());
    [$copyGroup] = syncCopyWorld();
    $copy = app(StartTaskSyncAction::class)->execute($copyGroup, 'test', null);
    WorkflowStartIntents::match('sync_copy', app(DirectOperation::class)->workflowInputs($copy));
});

/**
 * The engine's machine bus for a sync: the Node reports `$actions`, content goes to its keys, and every order is kept decoded,
 * unless its publication claim refuses.
 */
function syncEngineBus(array $actions, array $features = SyncEngineFeatures): MachineBus
{
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.engine.kinds' => ['tasks.sync'], 'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair))]);
    $bus = new class($actions, $features) implements MachineBus
    {
        /** @var list<array<string, mixed>> */
        public array $orders = [];

        /** @var array<string, string> */
        public array $content = [];

        /** @var array<int, true> */
        public array $answered = [];

        public function __construct(private readonly array $actions, private readonly array $features) {}

        public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
        {
            if ($claim === null || $claim()) {
                $this->orders[] = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
            }
        }

        public function publishStart(int $operation): void {}

        public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

        public function nudge(int $operation, string $id): void {}

        public function putContent(int $node, string $content): array
        {
            $this->content[$sha = hash('sha256', $content)] = $content;

            return ['sha256' => $sha];
        }

        public function nodeActions(int $node): array
        {
            return $this->actions;
        }

        public function nodeTargetActions(int $node): array
        {
            return [];
        }

        /** After this many reads, the Node's features can no longer be read. */
        public int $featureReads = PHP_INT_MAX;

        public function nodeFeatures(int $node): array
        {
            return $this->featureReads-- <= 0 ? throw new RuntimeException('$KV.NODES unreadable') : $this->features;
        }

        public function nodeClock(int $node): ?bool
        {
            return true;
        }
    };
    app()->instance(MachineBus::class, $bus);

    return $bus;
}

const SyncEngineActions = ['instance.fetch_branch', 'git.history.read', 'git.worktree.read', 'git.ref.ensure', 'git.bundle.ensure', 'git.fetch', 'file.ensure', 'account.read',
    'file.read'];

const SyncEngineFeatures = ['instance.fetch_seed', 'git.history.ref', 'git.history.common_paths', 'git.fetch.objects_only', 'git.worktree.renames',
    'git.worktree.counts_only', 'git.at_safe_directory', 'git.at_overridden_keys'];

/** @return array{Operation, Task, Instance, object} */
function syncOnEngine(): array
{
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    return [$operation->refresh(), $group, $copy, $bus];
}

/** @param array<string, mixed> $order */
function syncReceipt(int $node, array $order, array $fields): void
{
    app(Engine::class)->onReceipt(['node' => $node, 'line' => [
        'action' => $order['action'], 'target' => $order['target'], 'operation' => $order['operation'], ...$fields]]);
}

/**
 * Answers each of the sync's orders not answered yet whose step `$answers` names, in turn, also the orders the answers bring:
 * a list of receipt fields, or a closure of the order. Answers the steps it answered.
 *
 * @param  array<string, array<string, mixed>|Closure>  $answers
 * @return list<string>
 */
function syncAnswer(object $bus, int $node, array $answers): array
{
    $answered = [];
    for ($index = 0; ($order = $bus->orders[$index] ?? null) !== null; $index++) {
        $step = explode(':', $order['operation'], 2)[1];
        if (isset($bus->answered[$index]) || ! array_key_exists($step, $answers)) {
            continue;
        }
        $bus->answered[$index] = true;
        $fields = $answers[$step];
        syncReceipt($node, $order, $fields instanceof Closure ? $fields($order) : $fields);
        $answered[] = $step;
    }

    return $answered;
}

/** @return array<string, mixed> */
function syncOutput(mixed $value): array
{
    return ['status' => 'output', 'stdout' => json_encode($value, JSON_THROW_ON_ERROR)];
}

/** @return array<string, mixed> */
function syncTree(string $branch, string $head, int $modified = 0, int $untracked = 0, int $stashes = 0): array
{
    // A counted read (`counts_only`): the branch raw, as `symbolic-ref --short` printed it without its newline.
    return ['state' => 'present', 'head' => $head, 'branch' => $branch, 'branch_exists' => true, 'toplevel' => '/srv/workspace', 'modified' => $modified,
        'untracked' => $untracked, 'stashes' => $stashes];
}

/**
 * The receipts of a sync of a copy behind main: the copy lacks the head (`O` → `H`), so the import runs, and the ref moves.
 *
 * @return array<string, array<string, mixed>|Closure>
 */
function syncBehind(Task $group, array $tree = [], array $paths = ['base_count' => 0, 'count' => 0, 'names' => []]): array
{
    [$head, $origin, $branch, $start] = [str_repeat('c', 40), str_repeat('b', 40), str_repeat('d', 40), str_repeat('a', 40)];
    $tree = $tree === [] ? syncTree('task-'.$group->id, $branch) : $tree;

    return ['fetch' => syncOutput(['commit' => $head]), 'read-ref' => syncOutput(['answers' => [$origin, []]]), 'kept' => syncOutput($tree),
        'scratch-absent' => ['status' => 'applied', 'changes' => 0], 'scratch' => ['status' => 'applied', 'changes' => 1],
        'pin-read' => syncOutput(['answers' => [null]]), 'gid' => syncOutput(['state' => 'present', 'user' => 'agent', 'uid' => 1000, 'gid' => 1001, 'group' => 'agent', 'home' => '/home/agent']),
        'guest-absent' => ['status' => 'applied', 'changes' => 0], 'pin' => syncOutput(['commit' => $head, 'changes' => 1]),
        'guest' => ['status' => 'applied', 'changes' => 1],
        'bundle' => syncOutput(['path' => '/var/tmp/x/base.bundle', 'sha256' => str_repeat('f', 64), 'bytes' => 9, 'heads' => [], 'prerequisites' => [], 'changes' => 1]),
        'push' => ['status' => 'applied', 'changes' => 1], 'import' => syncOutput(['commit' => $head, 'changes' => 1]),
        'move' => syncOutput(['commit' => $head, 'changes' => 1]), 'facts' => syncOutput(['answers' => [$head, [$start], 2, str_repeat('9', 40)]]),
        'kept-after' => syncOutput($tree), 'paths' => syncOutput(['answers' => [$paths]]),
        'approved' => syncOutput(['answers' => [true]]),
        ...syncClearAnswers('drop'), ...syncClearAnswers('clear'), ...syncClearAnswers('clear_after_failure')];
}

/** @return array<string, array<string, mixed>> */
function syncClearAnswers(string $prefix): array
{
    return ["{$prefix}-scratch" => ['status' => 'applied', 'changes' => 1],
        "{$prefix}-mirror" => syncOutput(['state' => 'present', 'type' => 'file', 'sha256' => str_repeat('a', 64), 'uid' => 0, 'gid' => 0, 'mode' => '0644']),
        "{$prefix}-pin-read" => syncOutput(['answers' => [str_repeat('c', 40)]]),
        "{$prefix}-unpin" => syncOutput(['commit' => null, 'changes' => 1]), "{$prefix}-staging" => ['status' => 'applied', 'changes' => 0],
        "{$prefix}-guest" => ['status' => 'applied', 'changes' => 1]];
}

/** @return array<string, mixed> */
function syncOrder(object $bus, Operation $operation, string $step): array
{
    return collect($bus->orders)->firstWhere('operation', $operation->id.':'.$step) ?? throw new RuntimeException("No order for [{$step}].");
}

it('runs a sync of a copy behind main on catalogue primitives alone: the head bundled from the pinned mirror, only the remote ref moved, the scratch cleared, the evidence as before', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    [$head, $origin, $branch] = [str_repeat('c', 40), str_repeat('b', 40), str_repeat('d', 40)];
    $in = ['instance' => ['project' => 'orbit-instances', 'name' => 'instance-'.$copy->id]];
    $agent = [...$in, 'user' => 'agent'];
    $mirror = '/var/lib/orbit/instance-repositories/'.$copy->id.'.git';

    expect(Engine::owns($operation))->toBeTrue()->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $copy->id))
        ->and(syncAnswer($bus, $copy->node_id, syncBehind($group)))->toBe(['fetch', 'read-ref', 'kept', 'scratch-absent', 'pin-read', 'gid', 'guest-absent', 'scratch',
            'pin', 'guest', 'bundle', 'push', 'import', 'drop-scratch', 'drop-mirror', 'drop-pin-read', 'drop-unpin', 'drop-staging', 'drop-guest', 'move', 'facts', 'kept-after', 'paths', 'clear-scratch', 'clear-mirror', 'clear-pin-read', 'clear-unpin', 'clear-staging', 'clear-guest']);

    // Every order names a catalogue primitive on the Node or in the copy; no predating import or cleanup action is sent.
    expect(array_values(array_unique(array_column($bus->orders, 'action'))))->toBe(['instance.fetch_branch', 'git.history.read', 'git.worktree.read', 'file.ensure',
        'account.read', 'git.ref.ensure', 'git.bundle.ensure', 'git.fetch', 'file.read'])
        ->and(array_unique(array_column($bus->orders, 'target')))->toBe([0 => $copy->node_id.':fetch-'.$copy->id, 1 => (string) $copy->node_id])
        ->and(syncOrder($bus, $operation, 'read-ref')['input'])->toBe(['repository' => '/srv/workspace', 'at' => $agent, 'budget_ms' => 10_000,
            'queries' => [['ref' => 'refs/remotes/origin/main'], ['holds' => [$head]]]])
        // A staged rename counts once in the status counts, as main's porcelain v1 status did (N2).
        ->and(syncOrder($bus, $operation, 'kept')['input'])->toBe(['worktree' => '/srv/workspace', 'at' => $agent, 'budget_ms' => 10_000, 'renames' => true, 'counts_only' => true])
        ->and(syncOrder($bus, $operation, 'kept-after')['input'])->toBe(syncOrder($bus, $operation, 'kept')['input'])
        ->and(syncOrder($bus, $operation, 'scratch')['input'])->toBe(['state' => 'directory', 'path' => '/var/tmp/orbit-task-base-'.$copy->id,
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0700']])
        ->and(syncOrder($bus, $operation, 'pin')['input'])->toBe(['repository' => $mirror, 'ref' => 'refs/orbit/task-base-'.$copy->id, 'state' => 'present',
            'commit' => $head, 'expect' => null])
        ->and(syncOrder($bus, $operation, 'bundle')['input'])->toBe(['repository' => $mirror, 'ref' => 'refs/orbit/task-base-'.$copy->id,
            'exclude' => [$origin, $branch], 'path' => '/var/tmp/orbit-task-base-'.$copy->id.'/base.bundle', 'mode' => '0600'])
        ->and(syncOrder($bus, $operation, 'guest')['input'])->toBe(['at' => $in, 'state' => 'directory', 'path' => '/tmp/orbit-task-base-'.$copy->id,
            'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0755']])
        ->and(syncOrder($bus, $operation, 'push')['input'])->toBe(['at' => $in, 'state' => 'file', 'path' => '/tmp/orbit-task-base-'.$copy->id.'/base.bundle',
            'content' => ['node_file' => '/var/tmp/orbit-task-base-'.$copy->id.'/base.bundle'], 'source_sha256' => str_repeat('f', 64),
            'owner' => ['uid' => 0, 'gid' => 1001, 'mode' => '0640']])
        ->and(syncOrder($bus, $operation, 'import')['input'])->toBe(['repository' => '/srv/workspace', 'at' => $agent, 'ref' => 'refs/orbit/task-base-'.$copy->id,
            'source' => ['bundle' => ['path' => '/tmp/orbit-task-base-'.$copy->id.'/base.bundle']]])
        ->and(syncOrder($bus, $operation, 'move')['input'])->toBe(['repository' => '/srv/workspace', 'at' => $agent, 'ref' => 'refs/remotes/origin/main',
            'state' => 'present', 'commit' => $head, 'expect' => $origin])
        ->and(syncOrder($bus, $operation, 'facts')['input']['queries'])->toBe([['ref' => 'refs/remotes/origin/main'], ['holds' => [str_repeat('a', 40)]],
            ['count' => ['from' => $branch, 'to' => $head]], ['merge_base' => [$branch, $head]]]);
    $paths = syncOrder($bus, $operation, 'paths')['input']['queries'][0]['common_paths'];
    expect($paths['to'])->toBe($branch)->and($paths['base'])->toBe(str_repeat('9', 40))->and($paths['names'])->toBe(5)
        ->and($bus->content[$paths['against']['blob']['sha256']])->toBe(json_encode([$head]))
        ->and(syncOrder($bus, $operation, 'clear-unpin')['input'])->toBe(['repository' => $mirror, 'ref' => 'refs/orbit/task-base-'.$copy->id, 'state' => 'absent', 'expect' => $head])
        ->and(syncOrder($bus, $operation, 'clear-staging')['input'])->toBe(['state' => 'absent', 'path' => $mirror.'.seeding', 'recursive' => true])
        ->and(syncOrder($bus, $operation, 'clear-guest')['input'])->toBe(['at' => $in, 'state' => 'absent', 'path' => '/tmp/orbit-task-base-'.$copy->id, 'recursive' => true])
        ->and(json_encode($bus->orders))->not->toContain('x-access-token');

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Succeeded)->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(['default_branch' => 'main', 'default_commit' => $head, 'branch' => 'task-'.$group->id, 'branch_commit' => $branch,
            'behind_by' => 2, 'start' => str_repeat('a', 40), 'work' => ['state' => 'clean', 'head' => $branch, 'default_commit' => $head, 'empty' => true,
                'paths' => ['count' => 0, 'names' => []], 'uncommitted' => 0, 'untracked' => 0, 'stashes' => 0, 'approved_held' => null]])
        // The evidence the import answered on main, key for key.
        ->and(json_decode((string) OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'sync')->value('output'), true))
        ->toMatchArray(['bundled' => true, 'changed' => true]);
});

it('reads a copy\'s local work as before: the counts of the tree read, the stashes, the published path set and the approved commit', function (): void {
    [$group, $copy] = syncCopyWorld();
    $approved = str_repeat('7', 40);
    $published = [str_repeat('6', 40)];
    $runtime = $copy->runtime;
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $operation->update(['input' => [...$operation->input, 'copy' => [...$operation->input['copy'], 'approved' => $approved, 'published' => $published]]]);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $tree = syncTree('task-'.$group->id, str_repeat('d', 40), modified: 2, untracked: 3, stashes: 1);
    $answers = syncBehind($group, $tree, ['base_count' => 4, 'count' => 6, 'names' => ['a.php', 'b.php', 'c.php', 'd.php', 'e.php']]);
    $answers['facts'] = syncOutput(['answers' => [str_repeat('c', 40), [str_repeat('a', 40)], 0, str_repeat('9', 40), [$approved]]]);
    $answers['paths'] = syncOutput(['answers' => [['base_count' => 4, 'count' => 6, 'names' => ['a.php', 'b.php', 'c.php', 'd.php', 'e.php']]]]);
    syncAnswer($bus, $copy->node_id, $answers);

    expect(syncOrder($bus, $operation, 'facts')['input']['queries'][4])->toBe(['holds' => [$approved]])
        // The ancestry is a read of its own, so its failure loses no other fact (N3).
        ->and(syncOrder($bus, $operation, 'approved')['input']['queries'])->toBe([['is_ancestor' => [$approved, str_repeat('d', 40)]]])
        ->and($bus->content[syncOrder($bus, $operation, 'paths')['input']['queries'][0]['common_paths']['against']['blob']['sha256']])
        ->toBe(json_encode([str_repeat('c', 40), ...$published]))
        ->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result['work'])->toBe(['state' => 'dirty', 'head' => str_repeat('d', 40), 'default_commit' => str_repeat('c', 40), 'empty' => false,
            'paths' => ['count' => 6, 'names' => ['a.php', 'b.php', 'c.php', 'd.php', 'e.php']], 'uncommitted' => 2, 'untracked' => 3, 'stashes' => 1, 'approved_held' => true]);
});

it('answers an approved commit the copy does not hold as not held, without asking its ancestry', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $operation->update(['input' => [...$operation->input, 'copy' => [...$operation->input['copy'], 'approved' => str_repeat('7', 40)]]]);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $answers = syncBehind($group);
    $answers['facts'] = syncOutput(['answers' => [str_repeat('c', 40), [str_repeat('a', 40)], 2, str_repeat('9', 40), []]]);
    syncAnswer($bus, $copy->node_id, $answers);

    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'approved')->value('output'))->toBe('not needed')
        ->and(collect($bus->orders)->pluck('operation'))->not->toContain($operation->id.':approved')
        ->and($operation->refresh()->result['work']['approved_held'])->toBeFalse();
});

it('answers a held approved commit whose ancestry read fails as not held, and keeps every other fact, as main did (N3)', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $operation->update(['input' => [...$operation->input, 'copy' => [...$operation->input['copy'], 'approved' => str_repeat('7', 40)]]]);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $answers = syncBehind($group);
    $answers['facts'] = syncOutput(['answers' => [str_repeat('c', 40), [str_repeat('a', 40)], 2, str_repeat('9', 40), [str_repeat('7', 40)]]]);
    $answers['approved'] = ['status' => 'failed', 'code' => 'git.read_timeout'];
    syncAnswer($bus, $copy->node_id, $answers);

    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result['behind_by'])->toBe(2)
        ->and($operation->result['work']['approved_held'])->toBeFalse();
});

it('imports nothing and moves no ref when the copy already holds the head in its remote ref', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    $answers = syncBehind($group);
    $answers['read-ref'] = syncOutput(['answers' => [str_repeat('c', 40), [str_repeat('c', 40)]]]);
    syncAnswer($bus, $copy->node_id, $answers);

    expect(array_column($bus->orders, 'action'))->not->toContain('git.fetch')->not->toContain('git.bundle.ensure')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->whereIn('name', ['import', 'move', 'pin'])->pluck('output')->unique()->all())->toBe(['not needed'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and(json_decode((string) OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'sync')->value('output'), true))
        ->toMatchArray(['bundled' => false, 'changed' => false, 'behind_by' => 2]);
});

it('fails as the base ref mismatch when another writer moved the remote ref: a compare-and-swap conflict, or a move that found the ref at the head already', function (array $move): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'move' => $move]);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('tasks.base_ref_mismatch')
        ->and($operation->result)->toBe(['error_code' => 'tasks.base_ref_mismatch', 'failed_step' => 'Bring in the base'])
        ->and(array_column($bus->orders, 'operation'))->toContain($operation->id.':clear_after_failure-guest')
        ->and($operation->lock_key)->toBeNull();
})->with([
    'git.ref_conflict' => [['status' => 'failed', 'code' => 'git.ref_conflict']],
    'changes 0 with another expect (N1)' => [syncOutput(['commit' => str_repeat('c', 40), 'changes' => 0])],
]);

it('fails a sync whose copy refuses a configuration key as the import\'s failure, as main\'s step failure did', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'kept' => ['status' => 'failed', 'code' => 'git.repository_refused']]);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('tasks.sync_failed')
        ->and($operation->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Bring in the base']);
});

it('fails as a missing default branch when the origin lacks it, and still clears the scratch', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    expect(syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'fetch' => syncOutput(['commit' => null])]))
        // After an early failure too, the pin is read before any unpin: never inferred from the run's own steps.
        ->toBe(['fetch', 'clear_after_failure-scratch', 'clear_after_failure-mirror', 'clear_after_failure-pin-read', 'clear_after_failure-unpin', 'clear_after_failure-staging', 'clear_after_failure-guest']);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('tasks.default_branch_missing')
        ->and($operation->result)->toBe(['error_code' => 'tasks.default_branch_missing', 'failed_step' => 'Bring in the base'])
        // The public detail main's import answered, recorded as main recorded it.
        ->and($operation->state['native_failure'] ?? null)->toBe(['failed_step' => 'Bring in the base', 'detail' => 'the origin has no default branch', 'stderr_recorded' => true]);
});

it('compares the copy\'s branch and top folder as main did: Unicode white space trimmed, a detached HEAD as no branch', function (array $kept, string $detail): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    $tree = array_map(static fn (mixed $value): mixed => is_string($value) ? str_replace('TASK', 'task-'.$group->id, $value) : $value,
        [...syncTree('task-'.$group->id, str_repeat('d', 40)), ...$kept]);
    syncAnswer($bus, $copy->node_id, syncBehind($group, $tree));

    $plan = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'plan')->firstOrFail();
    $detail === '' ? expect($plan->status)->toBe('done')->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        : expect($plan->only(['status', 'error_code', 'error_detail']))->toBe(['status' => 'failed', 'error_code' => 'instance.sync_base_failed',
            'error_detail' => str_replace('TASK', 'task-'.$group->id, $detail)]);
})->with([
    'a branch with a no-break space after it' => [['branch' => "TASK\u{00A0}"], ''],
    'a top folder with a trailing line separator' => [['toplevel' => "/srv/workspace\u{2028}"], ''],
    'a detached HEAD' => [['branch' => null, 'branch_exists' => false], 'the workspace holds another branch'],
    // The branch the copy answered stays out of the recorded detail (Codex round 1).
    'another branch, named like a credential' => [['branch' => 'ghp_SYNTHETIC0123456789'], 'the workspace holds another branch'],
    'another top folder' => [['toplevel' => '/srv/other'], 'the workspace is not the copy\'s'],
    'an unborn branch' => [['head' => null, 'branch_exists' => false], 'git rev-parse: HEAD names no commit'],
]);

it('clears a stopped seed\'s staging and the copy\'s folder after a failed fetch left no mirror, as main\'s missing HEAD meant no pin', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();
    syncReceipt($copy->node_id, $bus->orders[0], ['status' => 'failed', 'code' => 'instance.branch_fetch_failed']);
    // The mirror the fetch would have made is not there: a pin read of it would answer git.repository_missing, and none is sent.
    $steps = syncAnswer($bus, $copy->node_id, [...syncClearAnswers('clear_after_failure'), 'clear_after_failure-mirror' => syncOutput(['state' => 'absent']),
        'clear_after_failure-pin-read' => ['status' => 'failed', 'code' => 'git.repository_missing']]);
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'like', 'clear_after_failure-%')->orderBy('id')->pluck('status', 'name')->all();

    expect($steps)->toBe(['clear_after_failure-scratch', 'clear_after_failure-mirror', 'clear_after_failure-staging', 'clear_after_failure-guest'])
        ->and($rows)->toBe(['clear_after_failure-scratch' => 'done', 'clear_after_failure-mirror' => 'done', 'clear_after_failure-pin-read' => 'done',
            'clear_after_failure-unpin' => 'done', 'clear_after_failure-staging' => 'done', 'clear_after_failure-guest' => 'done'])
        ->and(syncOrder($bus, $operation, 'clear_after_failure-staging')['input'])->toBe(['state' => 'absent', 'path' => '/var/lib/orbit/instance-repositories/'.$copy->id.'.git.seeding', 'recursive' => true])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('tasks.sync_failed');
});

it('stops a cleanup at a pin read that fails while the mirror is there, as main\'s read failure did, and fails the sync after a success', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'clear-pin-read' => ['status' => 'failed', 'code' => 'git.read_failed']]);

    expect(collect($bus->orders)->pluck('operation'))->not->toContain($operation->id.':clear-staging')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'clear-pin-read')->value('error_code'))->toBe('git.read_failed')
        ->and($operation->refresh()->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Discard the base scratch']);
});

it('fails a copy whose task branch shares its name with a tag, as main\'s short HEAD name did', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    // Git abbreviates HEAD's branch to `heads/<branch>` when a tag holds the short name; main compared that name and refused.
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'kept' => syncOutput(syncTree('heads/task-'.$group->id, str_repeat('d', 40)))]);

    $operation->refresh();
    expect($operation->error_code)->toBe('tasks.sync_failed')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'plan')->first()?->only(['error_code', 'error_detail']))
        ->toBe(['error_code' => 'instance.sync_base_failed', 'error_detail' => 'the workspace holds another branch'])
        ->and(collect($bus->orders)->pluck('operation'))->not->toContain($operation->id.':move')->not->toContain($operation->id.':import');
});

it('settles the ref move from its own receipt: a resend that finds the ref at the head found its own write', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    // The move's first send lost its done; the resend finds the ref at the head and changes nothing.
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'move' => function (array $order) use ($operation): array {
        OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'move')->update(['sends' => 2]);

        return syncOutput(['commit' => str_repeat('c', 40), 'changes' => 0]);
    }]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded);
});

it('fails a sync whose remote ref is gone before the read-back as the import\'s failure, as main\'s rev-parse did, not as a mismatch', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'facts' => syncOutput(['answers' => [null, [str_repeat('a', 40)], 2, str_repeat('9', 40)]])]);

    expect($operation->refresh()->error_code)->toBe('tasks.sync_failed')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'base')->value('error_code'))->toBe('instance.sync_base_failed');
});

it('fails a sync whose import did not bring the head, and a copy whose branch moved during the import', function (string $step, array $fields): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), $step => $fields]);

    expect($operation->refresh()->error_code)->toBe('tasks.sync_failed')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('error_code', 'instance.sync_base_failed')->count())->toBe(1);
})->with([
    'a bundle without the head' => ['import', syncOutput(['commit' => null, 'changes' => 0])],
    'a branch that moved' => ['kept-after', syncOutput(syncTree('task-0', str_repeat('8', 40)))],
    'a branch that went' => ['kept-after', syncOutput([...syncTree('task-0', str_repeat('d', 40)), 'branch_exists' => false])],
]);

/**
 * A sync bound before the release: the step rows main's flow bound, on the two deleted actions, in place of the composition's.
 *
 * @return array{Operation, Task, Instance, object}
 */
function syncBoundBeforeRelease(Closure $rows): array
{
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    app(StartSwampRun::class)->start($operation);
    OperationEngineStep::query()->where('operation_id', $operation->id)->delete();
    $node = $copy->node_id;
    foreach ([['fetch', 'instance.fetch_branch', "{$node}:fetch-{$copy->id}", [], false], ['sync', 'instance.sync_base', (string) $copy->id, ['fetch'], false],
        ['clear', 'instance.clear_base', (string) $copy->id, ['sync'], false], ['clear_after_failure', 'instance.clear_base', (string) $copy->id, [], true]] as [$name, $action, $target, $after, $failure]) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $node, 'action' => $action, 'target' => $target,
            'after' => $after, 'budget_ms' => 60_000, 'resend_ms' => 30_000, 'on_failure' => $failure, 'optional' => false, ...$rows($name)]);
    }

    return [$operation, $group, $copy, $bus];
}

it('fails a sync bound to the deleted import before the release cleanly, sending neither old action (Engine::retire)', function (): void {
    [$operation, , $copy, $bus] = syncBoundBeforeRelease(static fn (): array => []);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $steps = static fn (): array => OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()
        ->mapWithKeys(static fn (OperationEngineStep $step): array => [$step->name => [$step->status, $step->error_code]])->all();

    // The pending import and both cleanups fail at once with the import's code, before any order: the run ends there and sends
    // neither old action, nor the fetch that only an import would have used.
    $operation->refresh();
    expect($bus->orders)->toBe([])
        ->and($steps())->toBe(['fetch' => ['pending', null], 'sync' => ['failed', 'instance.sync_base_failed'], 'clear' => ['failed', 'instance.sync_base_failed'],
            'clear_after_failure' => ['failed', 'instance.sync_base_failed']])
        ->and($operation->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Bring in the base']);
});

it('fails a sent import order bound before the release, and ignores its late receipt (Engine::retire)', function (): void {
    [$operation, , $copy, $bus] = syncBoundBeforeRelease(static fn (string $name): array => match ($name) {
        'fetch' => ['status' => 'done', 'output' => json_encode(['commit' => str_repeat('c', 40)]), 'sends' => 1, 'first_sent_ms' => 1, 'done_ms' => 2],
        'sync' => ['status' => 'sent', 'sends' => 1, 'first_sent_ms' => 3, 'first_order_expires_ms' => now()->addMinutes(10)->getTimestampMs(), 'resend_at_ms' => 4],
        default => [],
    });
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $sync = static fn (): OperationEngineStep => OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'sync')->firstOrFail();

    expect($sync()->status)->toBe('failed')->and($sync()->error_code)->toBe('instance.sync_base_failed')
        ->and(array_column($bus->orders, 'action'))->not->toContain('instance.sync_base')->not->toContain('instance.clear_base');

    // The old order's receipt still comes: it settles nothing and changes no result.
    syncReceipt($copy->node_id, ['action' => 'instance.sync_base', 'target' => (string) $copy->id, 'operation' => $operation->id.':sync'],
        ['status' => 'output', 'stdout' => '{"bundled":true}']);
    $operation->refresh();
    expect($sync()->status)->toBe('failed')->and($sync()->late)->toBe(1)
        ->and($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Bring in the base']);
});

it('takes an unpin only as the ref absent: an answer that names a commit is no unpin', function (): void {
    [$operation, $group, $copy, $bus] = syncOnEngine();
    syncAnswer($bus, $copy->node_id, [...syncBehind($group), 'clear-unpin' => syncOutput(['commit' => str_repeat('c', 40), 'changes' => 0])]);

    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'clear-unpin')->value('error_code'))->toBe('engine.receipt_invalid')
        ->and($operation->refresh()->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Discard the base scratch']);
});

it('names the Swamp step of a failed fetch with the Swamp code', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();
    syncReceipt($copy->node_id, $bus->orders[0], ['status' => 'failed', 'code' => 'instance.branch_fetch_failed']);
    syncAnswer($bus, $copy->node_id, syncClearAnswers('clear_after_failure'));

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->result)->toBe(['error_code' => 'tasks.sync_failed', 'failed_step' => 'Bring in the base']);
});

it('starts the whole Swamp sync when the kind is off, the Node lacks an action or the intent is outside the flow', function (string $case): void {
    [$group] = syncCopyWorld();
    $bus = syncEngineBus($case === 'no clear action' ? array_values(array_diff(SyncEngineActions, ['file.ensure'])) : SyncEngineActions);
    if ($case === 'kind off') {
        config(['orbit.engine.kinds' => []]);
    }
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    if ($case === 'no copy') {
        $operation->update(['input' => Arr::except($operation->input, ['copy'])]);
    }

    expect(app(EngineKinds::class)->routes($operation->refresh()))->toBeFalse()
        ->and(fn () => app(TaskSyncEngineFlow::class)->steps(syncOperation()))->toThrow(EngineUnsupported::class)
        ->and($bus->orders)->toBe([]);
})->with(['kind off', 'no clear action', 'no copy']);

it('fences the copy itself: a removal of the copy is refused until the sync has its terminal receipts', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();

    expect(fn () => app(StartInstanceDestroyAction::class)->execute($copy->refresh(), true))
        ->toThrow(fn (ResourceOperationException $refusal) => expect($refusal->errorCode)->toBe('operation.target_busy'));

    syncReceipt($copy->node_id, $bus->orders[0], ['status' => 'failed', 'code' => 'instance.branch_fetch_failed']);
    syncAnswer($bus, $copy->node_id, syncClearAnswers('clear_after_failure'));
    expect($operation->refresh()->lock_key)->toBeNull()
        ->and(Operation::query()->where('kind', TaskSyncEngineFlow::Kind)->where('lock_key', OperationStore::lockKey('instance', $copy->id))->exists())->toBeFalse();
});

it('ends a cancel after the fetch was published once its receipt came: no new step, the scratch cleared, the Swamp cancel result', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();
    app(CancelOperationAction::class)->execute($operation->refresh());

    syncReceipt($copy->node_id, $bus->orders[0], ['status' => 'output', 'stdout' => json_encode(['commit' => str_repeat('c', 40)])]);
    expect(array_column($bus->orders, 'operation'))->toBe([$operation->id.':fetch', $operation->id.':clear_after_failure-scratch'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Running);

    syncAnswer($bus, $copy->node_id, syncClearAnswers('clear_after_failure'));
    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Cancelled)->and($operation->error_code)->toBeNull()
        ->and($operation->result ?? [])->toBe([])->and($operation->lock_key)->toBeNull();
});

it('ends a cancel before any order was published at once, with no field and no error', function (): void {
    [$group] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    app(StartSwampRun::class)->start($operation);
    app(CancelOperationAction::class)->execute($operation->refresh());
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    $operation->refresh();
    expect($bus->orders)->toBe([])->and($operation->status)->toBe(OperationStatus::Cancelled)->and($operation->error_code)->toBeNull()
        ->and($operation->result ?? [])->toBe([])->and($operation->lock_key)->toBeNull();
});

it('accepts only each step\'s own evidence: a bare done, a malformed head and an unread blob do not settle a step as success', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();
    $fetch = $bus->orders[0];
    // Content the executor could not read never ran this order: the step waits for its terminal result.
    syncReceipt($copy->node_id, $fetch, ['status' => 'failed', 'code' => 'blob.missing']);
    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'fetch')->value('status'))->toBe('sent');

    syncReceipt($copy->node_id, $fetch, ['status' => 'output', 'stdout' => '{"commit":"not-a-commit"}']);
    syncAnswer($bus, $copy->node_id, syncClearAnswers('clear_after_failure'));
    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('tasks.sync_failed')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'fetch')->value('error_code'))->toBe('engine.receipt_invalid');
});

it('fails a step whose order cannot be signed instead of waiting for a receipt that cannot come', function (): void {
    [$group] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $unsigned = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    app(StartSwampRun::class)->start($unsigned);
    // A target outside the signer's form: every send of this order is refused alike.
    OperationEngineStep::query()->where('operation_id', $unsigned->id)->where('name', 'fetch')->update(['target' => str_repeat('x', 129)]);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $unsigned->id]);
    expect(array_column($bus->orders, 'operation'))->toBe([$unsigned->id.':clear_after_failure-scratch']);
    syncAnswer($bus, $group->taskable->node_id, syncClearAnswers('clear_after_failure'));
    expect($unsigned->refresh()->status)->toBe(OperationStatus::Failed)->and($unsigned->lock_key)->toBeNull()
        ->and(OperationEngineStep::query()->where('operation_id', $unsigned->id)->where('name', 'fetch')->value('error_code'))->toBe('engine.order_invalid');
});

it('runs on Swamp a plan the flow does not cover', function (Closure $change): void {
    [$group, $copy] = syncCopyWorld();
    syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $change($operation, $copy);

    expect(app(EngineKinds::class)->routes($operation->refresh()))->toBeFalse();
})->with([
    'copy branch differs' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'branch' => 'task-999']]])],
    'empty runtime' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => []]]])],
    'another container' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => ['project' => 'orbit-instances', 'name' => 'instance-1']]]])],
    'lock file branch' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'workspace' => [...$o->input['workspace'], 'default_branch' => 'release.LOCK']]])],
    'published not a commit' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'published' => ['HEAD']]]])],
    'GitHub CLI access' => [fn (Operation $o, Instance $copy) => $copy->project->update(['source_access' => ProjectSourceAccess::GhCli])],
    'no seed feature' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['instance.fetch_seed'])))],
    // An executor of the 0.44.0 pin runs every action but takes neither git input the composition sends.
    'no ref query' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.history.ref'])))],
    'no path set query' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.history.common_paths'])))],
    'no objects-only fetch' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.fetch.objects_only'])))],
    // Without `renames` a staged rename would count twice in `uncommitted`.
    'no rename-aware status' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.worktree.renames'])))],
    // Without `counts_only` the status read lists every path and branch, and refuses names main's Git calls took.
    'no counted status' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.worktree.counts_only'])))],
    // Without `at_safe_directory` the copy's Git, run as `agent`, refuses the work tree `orbit` owns.
    'no trusted work tree' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.at_safe_directory'])))],
    // Without `at_overridden_keys` the git family refuses a copy whose configuration sets `core.hooksPath`, as Vite+'s hooks do.
    'no overridden keys' => [fn () => syncEngineBus(SyncEngineActions, array_values(array_diff(SyncEngineFeatures, ['git.at_overridden_keys'])))],
    // Inputs the primitives cannot carry, known before binding: `remotes/origin/<default>` past the git family's 255-byte ref, and
    // more published commits than `common_paths` compares beside the head.
    'a default branch the remote ref cannot carry' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'workspace' => [...$o->input['workspace'], 'default_branch' => str_repeat('b', 241)]]])],
    'a publish history past the path-set limit' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'],
        'published' => array_map(static fn (int $i): string => sprintf('%040x', $i), range(1, 5000))]]])],
    'no bundle action' => [fn () => syncEngineBus(array_values(array_diff(SyncEngineActions, ['git.bundle.ensure'])))],
    'no account read' => [fn () => syncEngineBus(array_values(array_diff(SyncEngineActions, ['account.read'])))],
    'a project name the executor refuses' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => ['project' => 'Team_A', 'name' => $o->input['copy']['runtime']['name']]]]])],
    'a project the executor does not resolve' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => ['project' => 'team-a', 'name' => $o->input['copy']['runtime']['name']]]]])],
    'a container that is not instance-<id>' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => ['project' => 'orbit-instances', 'name' => 'guest-2']]]])],
    'an unrelated seed mirror' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'source_mirror' => '/var/lib/orbit/instance-repositories/999.git']]])],
    'an unrelated repository' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'workspace' => [...$o->input['workspace'], 'repository' => 'https://github.com/other/repo.git']]])],
]);

it('admits a runtime whose members come in another order', function (): void {
    [$group] = syncCopyWorld();
    syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $runtime = $operation->input['copy']['runtime'];
    $operation->update(['input' => [...$operation->input, 'copy' => [...$operation->input['copy'], 'runtime' => ['name' => $runtime['name'], 'project' => $runtime['project']]]]]);

    expect(app(EngineKinds::class)->routes($operation->refresh()))->toBeTrue();
});

it('admits a Swamp sync exactly as before: it takes no Instance lock, beside another writer of the copy in either order', function (): void {
    [$group, $copy] = syncCopyWorld();
    $writer = static fn (): Operation => Operation::query()->create(['kind' => 'instance.mail_update', 'target_type' => 'instance', 'target_id' => $copy->id,
        'node_id' => $copy->node_id, 'status' => OperationStatus::Running, 'lock_key' => OperationStore::lockKey('instance', $copy->id), 'input' => [], 'state' => []]);
    $first = $writer();

    $sync = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    expect($sync->lock_key)->toBeNull();

    $first->update(['status' => OperationStatus::Succeeded, 'lock_key' => null]);
    expect($writer()->exists)->toBeTrue('a writer admitted after the sync');
});

it('refuses a sync whose copy\'s removal was admitted first, before it starts on either engine', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    // The removal's own records are not the subject; the refusal reads only the status.
    DB::unprepared('DROP TRIGGER instances_removal_status_update');
    $copy->update(['status' => InstanceState::Removing]);

    expect(fn () => app(StartSwampRun::class)->start($operation->refresh()))
        ->toThrow(fn (ResourceOperationException $refusal) => expect($refusal->errorCode)->toBe('operation.target_busy'));
    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe('operation.target_busy')
        ->and(Engine::owns($operation))->toBeFalse()->and($bus->orders)->toBe([])
        ->and($operation->state['swamp_run_id'] ?? null)->toBeNull('no Swamp run was started either');
});

it('mints the credential again and uploads it with the first order when the Gateway cache lost it before any publication', function (): void {
    [$group] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    app(StartSwampRun::class)->start($operation);
    Cache::forget('tasks.sync.credential.'.$operation->id);

    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    $sha = $bus->orders[0]['input']['credential']['blob']['sha256'];
    expect($bus->content)->toHaveKey($sha)
        ->and($operation->refresh()->state['engine_credential']['sha256'])->toBe($sha);
});

it('rebuilds a resend from the credential reference the Operation kept when the Gateway cache lost the credential', function (): void {
    [$operation, , , $bus] = syncOnEngine();
    $first = $bus->orders[0]['input']['credential'];
    Cache::forget('tasks.sync.credential.'.$operation->id);

    $this->travel(70)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($bus->orders)->toHaveCount(2)->and($bus->orders[1]['input']['credential'])->toBe($first)
        ->and($operation->refresh()->state['engine_credential']['sha256'])->toBe($first['blob']['sha256']);
});

it('keeps the admitted credential for every resend of the Operation, past the token\'s hour', function (): void {
    [$operation, , , $bus] = syncOnEngine();
    $first = $bus->orders[0]['input']['credential'];

    $this->travel(61)->minutes();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($bus->orders)->toHaveCount(2)->and($bus->orders[1]['input']['credential'])->toBe($first);
});

it('builds resends, the import and cleanup from the pinned intent after the Project changed its access', function (): void {
    [$operation, , $copy, $bus] = syncOnEngine();
    $copy->project->update(['source_access' => ProjectSourceAccess::GhCli]);

    $this->travel(70)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect($bus->orders)->toHaveCount(2)->and($bus->orders[1]['operation'])->toBe($operation->id.':fetch');

    syncReceipt($copy->node_id, $bus->orders[1], ['status' => 'failed', 'code' => 'instance.branch_fetch_failed']);
    expect(array_column($bus->orders, 'operation'))->toBe([$operation->id.':fetch', $operation->id.':fetch', $operation->id.':clear_after_failure-scratch']);
    syncAnswer($bus, $copy->node_id, syncClearAnswers('clear_after_failure'));
    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull();
});

it('starts the run routing admitted even when the Node\'s features can no longer be read', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    // Routing reads them once; binding and every later step build from the pinned intent alone.
    $bus->featureReads = 1;
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    expect(Engine::owns($operation->refresh()))->toBeTrue()->and(array_column($bus->orders, 'operation'))->toBe([$operation->id.':fetch']);
});

it('mints the read credential once per Operation and sends the same one again', function (): void {
    [$operation, , , $bus] = syncOnEngine();
    $first = $bus->orders[0]['input']['credential'];

    $this->travel(70)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    expect($bus->orders)->toHaveCount(2)->and($bus->orders[1]['input']['credential'])->toBe($first)
        ->and(Cache::has('tasks.sync.credential.'.$operation->id))->toBeTrue();
});

it('starts the unchanged Swamp workflow for a plan the engine does not cover, through the start itself', function (Closure $change): void {
    [$group] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $change($operation);
    $socket = syncSwampSocket();

    try {
        app(StartSwampRun::class)->start($operation->refresh());
    } catch (ResourceOperationException $exception) {
        expect($exception->errorCode)->not->toBe('operation.target_busy');
    }

    $runs = array_values(array_filter($socket->sent, static fn (array $frame): bool => $frame['type'] === 'workflow.run'));
    expect($runs)->toHaveCount(1)->and($runs[0]['payload']['workflowIdOrName'])->toBe('operation-task-sync-copy')
        ->and(Engine::owns($operation->refresh()))->toBeFalse()->and($bus->orders)->toBe([]);
})->with([
    'a numeric-string instance id' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'instance_id' => (string) $o->input['instance_id']]])],
    'no instance id' => [fn (Operation $o) => $o->update(['input' => Arr::except($o->input, ['instance_id'])])],
    'an unknown instance id' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'instance_id' => 999_999]])],
]);

/** A Swamp socket that answers the run-time vault copies and records every frame; a `workflow.run` frame ends the start there. */
function syncSwampSocket(): object
{
    $socket = new class implements WebSocketClient
    {
        /** @var list<array<string, mixed>> */
        public array $sent = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void {}

        public function send(array $message): void
        {
            $this->sent[] = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            $frame = end($this->sent);
            if ($frame['type'] === 'workflow.run') {
                throw new RuntimeException('the fixture ends here');
            }

            return [['id' => $frame['id'], 'type' => $frame['type'], 'payload' => ['data' => [
                'vaultName' => $frame['payload']['vaultName'] ?? '', 'secretKey' => $frame['payload']['key'] ?? '', 'vaultType' => 'local_encryption']]]];
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    app()->instance(WebSocketClient::class, $socket);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.run_token' => 'run-token']);

    return $socket;
}

/** Marks the copy as being removed; the removal's own records are not the subject. */
function syncCopyRemoving(Instance $copy): void
{
    DB::unprepared('DROP TRIGGER instances_removal_status_update');
    $copy->update(['status' => InstanceState::Removing]);
}

/** @return list<array<string, mixed>> */
function syncSwampRuns(object $socket): array
{
    return array_values(array_filter($socket->sent, static fn (array $frame): bool => $frame['type'] === 'workflow.run'));
}

it('refuses a sync beside a confirmed removal of its copy before routing, also when the Swamp fallback would take it', function (Closure $unsupported): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    $unsupported($operation);
    syncCopyRemoving($copy);
    $socket = syncSwampSocket();

    expect(fn () => app(StartSwampRun::class)->start($operation->refresh()))
        ->toThrow(fn (ResourceOperationException $refusal) => expect($refusal->errorCode)->toBe('operation.target_busy'));
    expect(syncSwampRuns($socket))->toBe([])->and($bus->orders)->toBe([])->and($operation->refresh()->error_code)->toBe('operation.target_busy')
        ->and(Cache::has('tasks.sync.credential.'.$operation->id))->toBeFalse('no credential was minted');
})->with([
    'the Node lacks the cleanup action' => [fn () => syncEngineBus(array_values(array_diff(SyncEngineActions, ['file.ensure'])))],
    'the Node lacks the seed feature' => [fn () => syncEngineBus(SyncEngineActions, [])],
    'a runtime the executor does not resolve' => [fn (Operation $o) => $o->update(['input' => [...$o->input, 'copy' => [...$o->input['copy'], 'runtime' => ['project' => 'team-a', 'name' => $o->input['copy']['runtime']['name']]]]])],
]);

it('refuses a sync while a removal of its copy is admitted and not ended', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(['instance.fetch_branch']);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    Operation::query()->create(['kind' => 'instance.destroy', 'target_type' => 'instance', 'target_id' => $copy->id, 'node_id' => $copy->node_id,
        'status' => OperationStatus::Queued, 'input' => [], 'state' => []]);
    $socket = syncSwampSocket();

    expect(fn () => app(StartSwampRun::class)->start($operation->refresh()))
        ->toThrow(fn (ResourceOperationException $refusal) => expect($refusal->errorCode)->toBe('operation.target_busy'));
    expect(syncSwampRuns($socket))->toBe([]);
});

it('starts the Swamp sync beside a removal exactly as before while the kind is off', function (): void {
    [$group, $copy] = syncCopyWorld();
    syncEngineBus(SyncEngineActions);
    config(['orbit.engine.kinds' => []]);
    $operation = app(StartTaskSyncAction::class)->execute($group, 'test', null);
    syncCopyRemoving($copy);
    $socket = syncSwampSocket();

    try {
        app(StartSwampRun::class)->start($operation->refresh());
    } catch (ResourceOperationException $exception) {
        expect($exception->errorCode)->not->toBe('operation.target_busy');
    }

    expect(syncSwampRuns($socket))->toHaveCount(1);
});

it('binds signed copy sync atomically to the selected worker and keeps the ordinary API replay and projection', function (): void {
    [$group, $copy] = syncCopyWorld();
    $bus = syncEngineBus(SyncEngineActions);
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $copy->node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    config(['orbit.rust_task_sync' => true, 'orbit.rust_engine_socket' => '/test/sync-worker.sock']);

    // The test database stays in memory. Give the worker identity probe a distinct fixture inode.
    $identity = tempnam(sys_get_temp_dir(), 'sync-worker-id-');
    $connection = DB::connection();
    $database = $connection->getDatabaseName();
    $connection->setDatabaseName($identity);
    $this->beforeApplicationDestroyed(static function () use ($identity, $connection, $database): void {
        $connection->setDatabaseName($database);
        unlink($identity);
    });
    $store = stat($identity);
    Http::preventStrayRequests();
    Http::fake([
        '*/engine/local-plans' => Http::response([
            'plans' => [TaskSyncEngineFlow::RustPlan], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
        ]),
        '*/engine/event' => Http::response(status: 204),
    ]);

    $path = "/api/v1/tasks/{$group->id}/sync";
    $first = $this->postJson($path, headers: ['Idempotency-Key' => 'sync-rust-owner'])->assertAccepted();
    $operation = Operation::query()->findOrFail($first->json('data.id'));
    expect($operation->status)->toBe(OperationStatus::Queued);
    $key = 'tasks.sync.credential.'.$operation->id;
    $credential = "https://x-access-token:fixture-only@github.com\n";
    $digest = hash('sha256', $credential);
    Cache::put($key, Crypt::encryptString($credential));
    $operation->forceFill(['state' => [...$operation->state, 'engine_credential' => ['sha256' => $digest, 'source_access' => 'github_app']]])->save();

    app(StartSwampRun::class)->start($operation);
    $operation->refresh();
    expect($operation->lock_key)->toBe('instance:'.$copy->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($bus->content)->toBe([$digest => $credential])
        ->and($bus->orders)->toBe([]);
    $fetch = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'fetch')->firstOrFail();
    $fetch->update(['status' => 'sent', 'sends' => 1, 'first_order_expires_ms' => Engine::nowMs(), 'resend_at_ms' => Engine::nowMs()]);
    Cache::forget($key);
    config(['orbit.rust_task_sync' => false]);
    $this->travel(61)->minutes();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect(Cache::has($key))->toBeFalse()
        ->and($operation->refresh()->state['engine_credential']['sha256'])->toBe($digest)
        ->and($bus->content)->toBe([$digest => $credential])
        ->and($bus->orders)->toBe([]);

    // A real worker supplies the durable evidence before returning 204. Exercise the PHP side of that handoff.
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id);
    (clone $steps)->where('on_failure', false)->update(['status' => 'done']);
    $head = str_repeat('c', 40);
    $branchCommit = str_repeat('a', 40);
    $evidence = ['default_branch' => 'main', 'default_commit' => $head, 'branch' => 'task-'.$group->id,
        'branch_commit' => $branchCommit, 'behind_by' => 2, 'start' => $branchCommit,
        'work' => ['state' => 'clean'], 'bundled' => false, 'changed' => true];
    (clone $steps)->where('name', 'sync')->firstOrFail()->update(['output' => json_encode($evidence, JSON_THROW_ON_ERROR)]);
    $operation->forceFill(['state' => [...$operation->state, 'engine' => [...$operation->state['engine'], 'finished_ms' => Engine::nowMs()]]])->save();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    $read = $this->getJson('/api/v1/operations/'.$operation->id)->assertOk()
        ->assertJsonPath('data.status', 'succeeded');
    expect($read->json('data.result'))->toBe(Arr::except($evidence, ['bundled', 'changed']))
        ->and($operation->refresh()->lock_key)->toBeNull();
    $this->postJson($path, headers: ['Idempotency-Key' => 'sync-rust-owner'])->assertAccepted()
        ->assertJsonPath('data.id', $operation->id);
    expect(Operation::query()->where('kind', OperationKinds::TasksSync)->count())->toBe(1);

    Http::assertSentCount(3);
    Http::assertSent(fn ($request) => str_ends_with($request->url(), '/engine/event')
        && $request->data() === ['subject' => 'orbit.engine.deadline', 'operation' => $operation->id]);
});
