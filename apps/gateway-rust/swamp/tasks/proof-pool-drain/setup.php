<?php

declare(strict_types=1);

use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceState;
use App\Domain\Proof\ProofWarmPool;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\ProofWarmCopy;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'cleanup') {
    $fixture = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture): void {
        $node = Node::query()->findOrFail(3);
        $node->roles()->whereKey($fixture['proof_role'])->update(['role' => 'app-dev']);
        $settings = $node->settings ?? [];
        unset($settings['ci']);
        if ($fixture['prior_ci'] !== null) {
            $settings['ci'] = $fixture['prior_ci'];
        }
        $node->updateQuietly(['settings' => $settings === [] && $fixture['null_settings'] ? null : $settings]);
        $groupIds = $fixture['all_groups'] ?? [];
        $instanceIds = $fixture['all_instances'] ?? [];
        $operations = DB::table('operations')
            ->where(static function ($query) use ($groupIds, $instanceIds): void {
                if ($groupIds !== []) {
                    $query->orWhere(static fn ($q) => $q->where('target_type', 'task_group')->whereIn('target_id', $groupIds));
                }
                if ($instanceIds !== []) {
                    $query->orWhere(static fn ($q) => $q->where('target_type', 'instance')->whereIn('target_id', $instanceIds));
                }
            })
            ->pluck('id');
        if ($operations->isNotEmpty()) {
            DB::table('rust_firewall_starts')->whereIn('operation_id', $operations)->delete();
            DB::table('route_withdrawal_holds')->whereIn('operation_id', $operations)->delete();
            DB::table('route_publication_holds')->whereIn('operation_id', $operations)->delete();
            DB::table('operation_engine_steps')->whereIn('operation_id', $operations)->delete();
            DB::table('operation_idempotency_aliases')->whereIn('operation_id', $operations)->delete();
            DB::table('operations')->whereIn('id', $operations)->delete();
        }
        if ($groupIds !== []) {
            DB::table('proof_warm_copies')->whereIn('task_id', $groupIds)->delete();
        }
        if ($instanceIds !== []) {
            DB::table('database_execution_intents')->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->delete();
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
            DB::table('instances')->whereIn('id', $instanceIds)->delete();
        }
        if ($groupIds !== []) {
            DB::table('tasks')->whereIn('id', $groupIds)->update(['taskable_type' => null, 'taskable_id' => null]);
            DB::table('task_questions')->whereIn('task_id', $groupIds)->delete();
            DB::table('task_comments')->whereIn('task_group_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('parent_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('id', $groupIds)->delete();
        }
        if (($fixture['peers'] ?? []) !== []) {
            DB::table('nodes')->whereIn('id', $fixture['peers'])->delete();
        }
    });
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings = app(SettingRepository::class);
    $priorDrain = $fixture['prior_drain'] ?? null;
    if ($priorDrain === null) {
        $settings->delete($scope, ProofWarmPool::DrainKey);
    } else {
        $settings->put($scope, ProofWarmPool::DrainKey, (string) $priorDrain);
    }
    if (! ($fixture['extension'] ?? true)) {
        app(TaskExtensionState::class)->disable();
    } else {
        app(TaskExtensionState::class)->enable();
    }

    return;
}

if ($argv[1] === 'set-extension') {
    $state = app(TaskExtensionState::class);
    if (($argv[2] ?? '1') === '1') {
        $state->enable();
    } else {
        $state->disable();
    }

    return;
}

if ($argv[1] === 'clear-drain') {
    app(SettingRepository::class)->delete(new SettingScope(SettingScopeType::Gateway), ProofWarmPool::DrainKey);

    return;
}

if ($argv[1] === 'seed-leg') {
    $slug = $argv[2];
    $leg = $argv[3];
    $containerIp = $argv[4];
    $nodeId = 3; // nested-app-dev
    $projectId = 2; // webtest
    $seedCommit = 'f32d7019cbd0ab0c378b3154c551d0c60c553ebc';

    $data = DB::transaction(static function () use ($slug, $leg, $containerIp, $nodeId, $projectId, $seedCommit): array {
        $defaultId = (int) Instance::query()->where('project_id', $projectId)->where('name', 'default')->value('id');
        $nestedProject = InstancePlacement::NestedProject;
        $seedTaken = now()->subMinutes(5)->format('Y-m-d H:i:s');

        // 1. Idle warm copy with a real live container in orbit-instances-nested.
        $idleGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $projectId,
            'title' => "Proof warm copy ({$leg} idle {$slug})",
            'brief' => 'Warm copy to be drained.',
            'status' => TaskGroupStatus::Reserved,
            'mode' => 'manual',
        ]));
        $idleInstance = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $projectId,
            'node_id' => $nodeId,
            'name' => "pd-{$leg}-idle-{$slug}",
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances-nested_pd-{$leg}-idle-{$slug}/rootfs/srv/workspace",
            'branch' => 'main',
            'starting_commit' => $seedCommit,
            'status' => InstanceState::Active,
            'php_version' => '8.5',
            'source_layout' => 'checkout',
            'task_workspace_owner_id' => $idleGroup->id,
        ]));
        $idleContainerName = "instance-{$idleInstance->id}";
        $idleInstance->updateQuietly([
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances-nested_{$idleContainerName}/rootfs/srv/workspace",
        ]);
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $idleInstance->id,
            'node_id' => $nodeId,
            'incus_project' => $nestedProject,
            'container_name' => $idleContainerName,
            'bridge_address' => $containerIp,
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            'idmap_size' => 1000000,
            'clone_source_instance_id' => $defaultId,
            'seed_commit' => $seedCommit,
            'seed_taken_at' => $seedTaken,
        ]));
        $idleGroup->updateQuietly(['taskable_type' => $idleInstance->getMorphClass(), 'taskable_id' => $idleInstance->id]);
        $idleWarm = ProofWarmCopy::query()->create([
            'task_id' => $idleGroup->id,
            'node_id' => $nodeId,
            'seed_commit' => $seedCommit,
            'seed_taken_at' => $seedTaken,
        ]);

        // 2. The open create holds the warm copy while it is provisioning.
        $busyGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $projectId,
            'title' => "Proof warm copy ({$leg} busy {$slug})",
            'brief' => 'Busy warm copy.',
            'status' => TaskGroupStatus::Reserved,
            'mode' => 'manual',
        ]));
        $busyInstance = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $projectId,
            'node_id' => $nodeId,
            'name' => "pd-{$leg}-busy-{$slug}",
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances-nested_pd-{$leg}-busy-{$slug}/rootfs/srv/workspace",
            'branch' => 'main',
            'starting_commit' => $seedCommit,
            'status' => InstanceState::CheckoutPrepared,
            'php_version' => '8.5',
            'source_layout' => 'checkout',
            'task_workspace_owner_id' => $busyGroup->id,
        ]));
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $busyInstance->id,
            'node_id' => $nodeId,
            'incus_project' => $nestedProject,
            'container_name' => "instance-{$busyInstance->id}",
            'bridge_address' => $leg === 'php' ? '10.253.1.233' : '10.253.1.234',
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            'idmap_size' => 1000000,
            'clone_source_instance_id' => $defaultId,
            'seed_commit' => $seedCommit,
            'seed_taken_at' => $seedTaken,
        ]));
        $busyGroup->updateQuietly(['taskable_type' => $busyInstance->getMorphClass(), 'taskable_id' => $busyInstance->id]);
        $busyWarm = ProofWarmCopy::query()->create([
            'task_id' => $busyGroup->id,
            'node_id' => $nodeId,
            'seed_commit' => $seedCommit,
            'seed_taken_at' => $seedTaken,
        ]);
        $busyOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'operation_version' => 1,
            'child_versions' => [],
            'kind' => 'instance.create',
            'target_type' => 'instance',
            'target_id' => $busyInstance->id,
            'node_id' => $nodeId,
            'lock_key' => "instance:{$busyInstance->id}",
            'input' => ['group_id' => $busyGroup->id],
            'state' => [],
            'status' => 'running',
            'sequence' => 1,
            'attempts' => 1,
            'triggered_by' => 'proof-pool',
        ]));

        // 3. Taken proof copy (owned by proof.command, no proof_warm_copies row — must stay untouched).
        $proofGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $projectId,
            'title' => "Proof run copy ({$leg} {$slug})",
            'brief' => 'Running proof copy.',
            'status' => TaskGroupStatus::Running,
            'mode' => 'manual',
        ]));
        $proofInstance = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $projectId,
            'node_id' => $nodeId,
            'name' => "pd-{$leg}-run-{$slug}",
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances-nested_pd-{$leg}-run-{$slug}/rootfs/srv/workspace",
            'branch' => 'main',
            'starting_commit' => $seedCommit,
            'status' => InstanceState::Active,
            'php_version' => '8.5',
            'source_layout' => 'checkout',
            'task_workspace_owner_id' => $proofGroup->id,
        ]));
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $proofInstance->id,
            'node_id' => $nodeId,
            'incus_project' => $nestedProject,
            'container_name' => "instance-{$proofInstance->id}",
            'bridge_address' => $leg === 'php' ? '10.253.1.235' : '10.253.1.236',
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            'idmap_size' => 1000000,
            'clone_source_instance_id' => $defaultId,
            'seed_commit' => $seedCommit,
            'seed_taken_at' => $seedTaken,
        ]));
        $proofGroup->updateQuietly(['taskable_type' => $proofInstance->getMorphClass(), 'taskable_id' => $proofInstance->id]);
        $proofOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'operation_version' => 1,
            'child_versions' => [],
            'kind' => 'proof.command',
            'target_type' => 'task_group',
            'target_id' => $proofGroup->id,
            'node_id' => 1,
            'lock_key' => null,
            'input' => ['group_id' => $proofGroup->id],
            'state' => [],
            'status' => 'running',
            'sequence' => 1,
            'attempts' => 1,
            'triggered_by' => 'gateway',
        ]));

        return [
            'idle_group' => $idleGroup->id,
            'idle_instance' => $idleInstance->id,
            'idle_container' => $idleContainerName,
            'idle_warm' => $idleWarm->id,
            'busy_group' => $busyGroup->id,
            'busy_instance' => $busyInstance->id,
            'busy_warm' => $busyWarm->id,
            'busy_op' => $busyOp->id,
            'proof_group' => $proofGroup->id,
            'proof_instance' => $proofInstance->id,
            'proof_op' => $proofOp->id,
        ];
    });

    echo json_encode($data, JSON_THROW_ON_ERROR);

    return;
}

// Initial setup: enable tasks extension, snapshot prior drain flag, create ungranted peer.
$slug = $argv[1];
$setup = DB::transaction(static function () use ($slug): array {
    $extension = app(TaskExtensionState::class);
    $previousExtension = $extension->enabled();
    $extension->enable();

    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings = app(SettingRepository::class);
    $priorDrain = $settings->get($scope, ProofWarmPool::DrainKey);
    $settings->delete($scope, ProofWarmPool::DrainKey);

    $node = Node::query()->findOrFail(3);
    $role = $node->roles()->where('role', 'app-dev')->sole();
    $priorSettings = $node->settings;
    $role->updateQuietly(['role' => 'ci-runner']);
    $node->updateQuietly(['settings' => [...($priorSettings ?? []), 'ci' => ['places' => 2, 'proof_only' => true]]]);
    if ($node->fresh()->placementEnvironment() !== 'development') {
        throw new RuntimeException('CI-only proof host must place development copies.');
    }

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => "pd-ungranted-{$slug}",
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.211',
        'public_ssh_host' => '10.45.0.211',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previousExtension,
        'proof_role' => $role->id,
        'prior_ci' => $priorSettings['ci'] ?? null,
        'null_settings' => $priorSettings === null,
        'prior_drain' => $priorDrain,
        'ungranted_peer_ip' => '10.45.0.211',
        'peers' => [$ungranted->id],
        'all_groups' => [],
        'all_instances' => [],
        'containers' => [],
    ];
});

echo json_encode($setup, JSON_THROW_ON_ERROR);
