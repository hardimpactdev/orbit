<?php

declare(strict_types=1);

namespace Tests\Feature\Tasks;

use PDO;
use PHPUnit\Framework\Attributes\Medium;
use Symfony\Component\Process\Process;
use Tests\TestCase;

#[Medium]
final class TaskDriveOverlapTest extends TestCase
{
    public function test_it_serializes_claims_and_manual_start_without_sqlite_busy(): void
    {
        $tmpDir = sys_get_temp_dir().'/orbit-drive-race-'.bin2hex(random_bytes(6));
        mkdir($tmpDir, 0777, true);
        $dbPath = $tmpDir.'/gateway.sqlite';
        touch($dbPath);

        try {
            $env = array_merge($_ENV, [
                'APP_ENV' => 'testing',
                'DB_CONNECTION' => 'sqlite',
                'DB_DATABASE' => $dbPath,
                'CACHE_STORE' => 'file',
                'CACHE_PREFIX' => 'race_'.basename($tmpDir),
            ]);

            $gatewayPath = var_export(base_path(), true);
            $setupScript = <<<PHP
    <?php
    require {$gatewayPath}.'/vendor/autoload.php';
    \$app = require {$gatewayPath}.'/bootstrap/app.php';
    \$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    Illuminate\Support\Facades\Artisan::call('migrate', ['--force' => true]);
    \$node = App\Models\Node::withoutEvents(fn () => App\Models\Node::query()->forceCreate([
        'name' => 'race-node', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit', 'tasks_max' => 1,
        'instance_bridge' => '10.210.0.0/24', 'ssh_host_fingerprint' => 'SHA256:race',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'race-key',
    ]));
    \$node->roles()->create(['role' => App\Domain\Nodes\RoleName::Gateway, 'status' => 'active']);
    \$node->roles()->create(['role' => App\Domain\Nodes\RoleName::AppDev, 'status' => 'active']);
    \$node->roles()->create(['role' => App\Domain\Nodes\RoleName::Swamp, 'status' => 'active']);
    app(App\Domain\Tasks\TaskExtensionState::class)->enable();
    \$project = App\Models\Project::query()->create([
        'name' => 'race', 'slug' => 'race', 'type' => App\Domain\Projects\ProjectType::LaravelPackage,
        'repository_url' => 'https://github.com/example/race.git',
        'default_branch' => 'main', 'root' => '.', 'source_facts_captured_at' => now(),
    ]);
    \$default = App\Models\Instance::query()->create([
        'project_id' => \$project->id, 'node_id' => \$node->id, 'name' => App\Domain\Instances\DefaultInstanceName::Name,
        'status' => App\Domain\Instances\InstanceState::Active, 'branch' => 'main', 'checkout_path' => '/srv/workspace',
    ]);
    App\Models\InstanceRuntime::query()->create([
        'instance_id' => \$default->id, 'node_id' => \$node->id, 'incus_project' => 'default',
        'container_name' => 'race-default', 'bridge_address' => '10.210.0.10',
        'power_state' => App\Domain\Instances\InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1', 'agent_version' => 'v1', 'seed_commit' => str_repeat('a', 40), 'seed_taken_at' => now(),
        'seed_agent_digest' => App\Jobs\Instances\RefreshDefaultAgentInstructions::wanted(\$project),
    ]);
    \$brief = "**Problem:**\n- Race.\n\n**Expected outcome:**\n- One wins.\n\n**Guardrails:**\n- Cap 1.\n\n**Proof:**\n- Test.";
    \$t1 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T1', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Automatic]);
    \$t2 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T2', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Automatic]);
    \$t3 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T3 Manual', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Manual]);
    echo json_encode(['node_id' => \$node->id, 't1' => \$t1->id, 't2' => \$t2->id, 't3' => \$t3->id]);
    PHP;
            $setupFile = $tmpDir.'/setup.php';
            file_put_contents($setupFile, $setupScript);
            $setup = new Process([PHP_BINARY, $setupFile], base_path(), $env, timeout: 10);
            $setup->mustRun();
            $ids = json_decode($setup->getOutput(), true, 512, JSON_THROW_ON_ERROR);

            $workerScript = <<<PHP
    <?php
    require {$gatewayPath}.'/vendor/autoload.php';
    \$app = require {$gatewayPath}.'/bootstrap/app.php';
    \$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    \$mode = \$argv[1];
    \$arg2 = \$argv[2];
    \$nodeId = (int) \$argv[3];
    if (\$mode === 'claim') {
        \$res = app(App\Actions\Tasks\ClaimTaskDriveAction::class)->execute(\$arg2, \$nodeId);
        echo json_encode(['won' => \$res['claimed'], 'status' => \$res['status']]);
    } else {
        \$group = App\Models\Task::topLevel()->findOrFail((int) \$arg2);
        \$read = [
            'asleep' => false,
            'hosts' => [
                \$nodeId => [
                    'ranges' => new App\Domain\Instances\IsolatedIdRanges([100000, 100000000], []),
                    'containers' => [],
                ],
            ],
            'agent' => ['digest' => App\Jobs\Instances\RefreshDefaultAgentInstructions::wanted(\$group->project)],
        ];
        try {
            config()->set('swamp.ssh_public_key', 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('x', 32)));
            Illuminate\Support\Facades\Queue::fake();
            \$op = App\Domain\Tasks\TaskNodeCapacity::lock(\$nodeId, static fn () => app(App\Domain\Tasks\TaskStart::class)->admitRead(\$group, 'operator', null, \$read));
            echo json_encode(['won' => true, 'status' => 'reserved', 'operation_id' => \$op->id]);
        } catch (App\Domain\Shared\ResourceOperationException \$e) {
            echo json_encode(['won' => false, 'status' => \$e->errorCode === 'tasks.node_full' ? 'node_full' : \$e->errorCode]);
        }
    }
    PHP;
            $workerFile = $tmpDir.'/worker.php';
            file_put_contents($workerFile, $workerScript);

            $runPair = static function (array $cmd1, array $cmd2) use ($env): array {
                $pipes1 = $pipes2 = [];
                $p1 = proc_open($cmd1, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes1, base_path(), $env);
                $p2 = proc_open($cmd2, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes2, base_path(), $env);
                $out1 = stream_get_contents($pipes1[1]);
                $err1 = stream_get_contents($pipes1[2]);
                $out2 = stream_get_contents($pipes2[1]);
                $err2 = stream_get_contents($pipes2[2]);
                fclose($pipes1[1]);
                fclose($pipes1[2]);
                fclose($pipes2[1]);
                fclose($pipes2[2]);
                expect(proc_close($p1))->toBe(0, (string) $err1);
                expect(proc_close($p2))->toBe(0, (string) $err2);

                return [
                    json_decode((string) $out1, true, 512, JSON_THROW_ON_ERROR),
                    json_decode((string) $out2, true, 512, JSON_THROW_ON_ERROR),
                ];
            };

            // 1) Overlapping claim-vs-claim on 1-slot Node.
            [$r1, $r2] = $runPair(
                [PHP_BINARY, $workerFile, 'claim', 'drive:conc-1', (string) $ids['node_id']],
                [PHP_BINARY, $workerFile, 'claim', 'drive:conc-2', (string) $ids['node_id']],
            );
            expect(($r1['won'] ? 1 : 0) + ($r2['won'] ? 1 : 0))->toBe(1);
            expect(($r1['status'] === 'node_full' ? 1 : 0) + ($r2['status'] === 'node_full' ? 1 : 0))->toBe(1);

            // Reset T1 to completed so 1 slot is free again, then run 2) overlapping claim-vs-manual-start.
            $database = new PDO('sqlite:'.$dbPath);
            $reset = $database->prepare("UPDATE tasks SET status = 'completed' WHERE id = ?");
            $reset->execute([$ids['t1']]);
            expect($reset->rowCount())->toBe(1);
            unset($reset, $database);

            [$c1, $m1] = $runPair(
                [PHP_BINARY, $workerFile, 'claim', 'drive:conc-3', (string) $ids['node_id']],
                [PHP_BINARY, $workerFile, 'manual', (string) $ids['t3'], (string) $ids['node_id']],
            );
            expect(($c1['won'] ? 1 : 0) + ($m1['won'] ? 1 : 0))->toBe(1, json_encode([$c1, $m1]));
            expect(($c1['status'] === 'node_full' ? 1 : 0) + ($m1['status'] === 'node_full' ? 1 : 0))->toBe(1, json_encode([$c1, $m1]));
        } finally {
            @unlink($dbPath);
            @unlink($tmpDir.'/setup.php');
            @unlink($tmpDir.'/worker.php');
            @rmdir($tmpDir);
        }
    }
}
