<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Node;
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
            'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check',
            'maintenance' => true, 'review_and_merge' => true, 'merge_check' => 'Required checks',
        ]);
        $project->forceFill(['id' => 32])->save();
        app(TaskExtensionState::class)->enable();
        Task::topLevel()->create([
            'id' => 1, 'project_id' => 32, 'title' => 'Prepare and merge a PR', 'brief' => 'Authorized non-copy PR.',
            'status' => 'running', 'orchestration' => 'external',
            'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/42',
            'watched_pr_number' => 42, 'watched_pr_state' => 'open',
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
