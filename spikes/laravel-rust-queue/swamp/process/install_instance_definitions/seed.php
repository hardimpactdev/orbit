<?php

declare(strict_types=1);

use App\Domain\AgentView\AgentStateView;
use App\Domain\NodeFacts\NodeFactKind;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\NodeFact;
use App\Models\ProcessDefinition;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$head = trim($argv[1] ?? '');
if (preg_match('/\A[a-f0-9]{40}\z/D', $head) !== 1) {
    throw new RuntimeException('Expected the commit of the disposable registration checkout.');
}
$node = Node::query()->findOrFail(2);
$node->update(['user' => 'orbit', 'settings' => ['apps' => ['path' => '/home/orbit/apps']]]);
NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => 1]);
$project = Project::query()->create([
    'name' => 'Registration proof', 'slug' => 'registration-proof', 'type' => 'node-package',
    'repository_url' => 'https://github.com/example/registration-proof.git', 'root' => '.', 'default_branch' => 'main',
]);
$checkout = '/home/orbit/apps/registration-proof/default';
Instance::query()->create([
    'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'checkout_path' => $checkout,
    'branch' => 'main', 'status' => 'reserved', 'provisioning_step' => 'registration',
    'registration_request_id' => (string) Str::uuid(), 'source_is_laravel' => false,
]);
ProcessDefinition::query()->create([
    'project_id' => $project->id, 'name' => 'registration-worker', 'environments' => ['development'],
    'spec' => ['runtime' => 'systemd', 'command' => ['/bin/sleep', 'infinity']],
]);
$fact = [
    'top_level' => $checkout, 'application' => $checkout, 'common_dir' => $checkout.'/.git',
    'linked' => false, 'worktrees' => [$checkout], 'origin' => $project->repositoryUrl(), 'owner' => 'orbit',
    'head' => $head, 'branch' => 'main', 'default_branch' => 'main', 'env' => null,
];
NodeFact::query()->create([
    'node_id' => $node->id, 'kind' => NodeFactKind::Checkout, 'subject' => $checkout,
    'data' => $fact, 'digest' => hash('sha256', json_encode($fact, JSON_THROW_ON_ERROR)),
    'observed_at' => now(), 'received_at' => now(),
]);
$view = app(AgentStateView::class);
if (! $view instanceof CacheAgentStateView) {
    throw new RuntimeException('Expected the Gateway cache for its observed Node state.');
}
$view->putNode($node->id, [], null, 1, CacheAgentStateView::now(), null);
$view->putSubscriber(true, true, 1);
