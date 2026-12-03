<?php

declare(strict_types=1);

use App\Domain\Routes\NativeRoutePublicationInput;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$directory = getenv('ORBIT_HOME');
$case = $argv[1];
$node = Node::query()->findOrFail(2);
Node::withoutEvents(static function () use ($node): void {
    $node->update(['tld' => 'parity.test', 'architecture' => 'x86_64']);
});
$node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
$project = Project::query()->create([
    'name' => 'Route proof', 'slug' => 'route-proof', 'type' => 'generic',
    'repository_url' => 'https://example.invalid/route-proof.git', 'default_branch' => 'main', 'root' => 'public',
]);
$instance = Instance::query()->create([
    'node_id' => 2, 'project_id' => $project->id, 'name' => 'route-proof',
    'checkout_path' => '/srv/route-proof', 'status' => 'source_resolved',
    'source_is_laravel' => false, 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
]);
$routes = match ($case) {
    'create' => [],
    'update' => [['old.parity.test', null]],
    'destroy' => [['sibling.parity.test', null], ['secondary.parity.test', 'secondary']],
};
foreach ($routes as [$domain, $webRoot]) {
    $route = Route::query()->create([
        'node_id' => 2, 'kind' => 'app', 'project_id' => $project->id, 'domain' => $domain,
        'provenance' => 'explicit', 'publication' => 'private', 'web_root' => $webRoot, 'status' => 'pending',
    ]);
    $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $route->update(['sites_published' => true, 'status' => 'active']);
}
$instance->update(['status' => 'active']);
if ($routes === []) {
    $render = app(NodeCaddyfileRenderer::class)->render($node->fresh());
    if (! $render->buildable()) {
        throw new RuntimeException('The empty Route fixture catalog could not be built.');
    }
    file_put_contents("$directory/prior.Caddyfile", $render->content);
} else {
    $catalog = app(NativeRoutePublicationInput::class)->snapshot($node->fresh(), app(DevelopmentSiteRepository::class)->all(), true);
    file_put_contents("$directory/prior.Caddyfile", $catalog['caddy']['content']);
}
