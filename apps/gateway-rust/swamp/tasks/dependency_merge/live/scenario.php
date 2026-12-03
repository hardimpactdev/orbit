<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Route;
use App\Models\TaskCheck;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;

switch ($action) {
    case 'seed':
        $gateway = new Node([
            'name' => 'proof-gateway', 'wireguard_ip' => '127.0.0.1', 'public_ssh_host' => '127.0.0.1',
            'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
        ]);
        Node::withoutEvents(fn () => $gateway->forceFill(['id' => 209])->save());
        foreach (['gateway', 'vpn', 'swamp'] as $role) {
            $gateway->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $project = new Project([
            'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
            'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check', 'type' => 'laravel-app',
            'maintenance' => true, 'review_and_merge' => true, 'merge_check' => 'Required checks',
        ]);
        $project->forceFill(['id' => 32])->save();
        app(TaskExtensionState::class)->enable();
        $production = new Node([
            'name' => 'proof-app-prod', 'wireguard_ip' => '127.0.0.3', 'public_ssh_host' => '127.0.0.3',
            'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
        ]);
        Node::withoutEvents(fn () => $production->forceFill(['id' => 210])->save());
        $production->roles()->create(['role' => 'app-prod', 'status' => 'active']);
        $instance = new Instance(['project_id' => 32, 'node_id' => 210, 'name' => 'default',
            'checkout_path' => '/srv/workspace', 'branch' => 'main', 'status' => 'active']);
        Instance::withoutEvents(fn () => $instance->forceFill(['id' => 17])->save());
        $route = Route::query()->create(['project_id' => 32, 'node_id' => 210, 'domain' => 'proof.example',
            'provenance' => 'explicit', 'publication' => 'public', 'status' => 'pending']);
        $instance->routes()->attach($route, ['position' => 0]);
        $route->update(['status' => 'active']);
        $url = 'https://github.com/nckrtl/launch/pull/42';
        $head = str_repeat('b', 40);
        $group = Task::topLevel()->create([
            'project_id' => 32, 'title' => 'Update one dependency', 'brief' => 'Swamp schedule: batch-'.str_repeat('a', 64),
            'status' => 'running', 'orchestration' => 'external', 'pr_url' => $url,
            'watched_pr_url' => $url, 'watched_pr_number' => 42, 'watched_pr_state' => 'open',
        ]);
        $group->forceFill(['created_by_node_id' => 209])->save();
        $child = $group->tasks()->create([
            'title' => 'Review the dependency', 'brief' => 'Review one package change.', 'status' => 'completed', 'position' => 1,
            'deliverables' => [['id' => 'package', 'type' => 'review', 'description' => 'Review the dependency update.']],
        ]);
        $check = TaskCheck::query()->create([
            'task_id' => $child->id, 'kind' => 'handoff', 'status' => 'passed', 'pid' => 1, 'process_started' => 'proof',
            'head_before' => $head, 'tree_before' => $head, 'commit_sha' => $head, 'started_at' => now(), 'finished_at' => now(),
        ]);
        Operation::query()->create([
            'kind' => 'tasks.publish', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => 209,
            'status' => 'succeeded', 'input' => ['check' => $check->id, 'repository' => 'nckrtl/launch'],
            'result' => ['commit' => $head, 'branch' => 'task-'.$group->id, 'pull_request_url' => $url, 'pull_request_number' => 42],
            'started_at' => now(), 'finished_at' => now(),
        ]);
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization',
            'https://github.com/apps/gate', file_get_contents(dirname($base).'/forge.key')));
        file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
        break;

    case 'bus':
        file_put_contents($base.'/worker.seed', GatewayBus::gatewaySeed());
        $configuration = GatewayBus::config() ?? throw new RuntimeException('Proof JetStream configuration unavailable.');
        file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $configuration));
        break;

    case 'subscribe':
        $subscriber = app(SwampRunSubscriber::class);
        while (true) {
            foreach (Operation::query()->whereIn('status', ['queued', 'running', 'waiting'])->pluck('id') as $id) {
                $subscriber->follow($id);
            }
            $subscriber->pass();
            usleep(100_000);
        }
}
