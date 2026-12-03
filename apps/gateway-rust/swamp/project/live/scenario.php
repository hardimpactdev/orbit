<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Projects\ScheduledProjectMaintenance;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\ProjectInspection;
use App\Models\Setting;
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
        $previous = str_repeat('a', 40);
        ProjectInspection::query()->create([
            'project_id' => 32, 'source_commit' => $previous,
            'manifests' => ['[".","composer","composer"]' => ['composer.json' => $previous, 'composer.lock' => $previous],
                '[".","npm","bun"]' => ['bun.lock' => $previous, 'package.json' => $previous]],
            'sources' => [], 'targets' => [], 'blocked' => [], 'inspected_at' => now(), 'registry_checked_at' => now(),
        ]);
        app(TaskExtensionState::class)->enable();
        Task::topLevel()->create([
            'project_id' => 32, 'title' => 'Watch a PR', 'brief' => 'A group without maintenance.',
            'status' => 'todo', 'orchestration' => 'external', 'implementer_model' => 'claude-opus-5-5',
            'reviewer_model' => 'claude-opus-5-5',
            'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/43', 'watched_pr_state' => 'open',
        ]);
        Setting::withoutEvents(fn () => Setting::query()->create([
            'scope_type' => SettingScopeType::Gateway, 'scope_id' => 0,
            'key' => ScheduledProjectMaintenance::StateKey, 'is_secret' => false,
            'value' => json_encode(['admissions' => ['32:routine' => ['key' => '32-routine-2026-11-02']]], JSON_THROW_ON_ERROR),
        ]));
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization',
            'https://github.com/apps/gate', file_get_contents($base.'/forge.key')));
        file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
        break;

    case 'bus':
        file_put_contents($base.'/worker.seed', GatewayBus::gatewaySeed());
        $configuration = GatewayBus::config() ?? throw new RuntimeException('Proof JetStream configuration unavailable.');
        file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $configuration));
        break;

    case 'observe':
        app(ScheduledProjectMaintenance::class)->applyScheduled(
            ScheduledProjectMaintenance::Workflow,
            ['id' => 'proof-tick', 'startedAt' => '2026-11-04T10:30:00Z', 'status' => 'succeeded'],
            ['tick_json' => json_encode(['projects' => [['id' => 32, 'repository' => 'github.com/nckrtl/launch',
                'default_branch' => 'main', 'check' => 'composer check',
                'keys' => ['routine' => '32-routine-2026-11-02', 'observe' => '32-observe-2026-11-04T10:30']]]], JSON_THROW_ON_ERROR)],
        );
        echo Operation::query()->where('kind', 'project.observe')->sole()->id;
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
