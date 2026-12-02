<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway-node', 'platform' => 'linux', 'status' => 'active',
        'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $project = Project::query()->create([
        'name' => 'panel', 'slug' => 'panel', 'repository_url' => 'https://github.com/example/panel.git',
    ]);
    $instance = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'dev', 'checkout_path' => '/apps/panel/dev',
    ]);
    $this->route = Route::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'domain' => 'panel-dev.orbit-panel.test',
        'provenance' => 'explicit', 'publication' => 'private',
    ]);
    $this->route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $this->route->update(['status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip]);
    $this->url = "https://gateway.orbit/api/v1/nodes/{$node->id}";
});

it('echoes the admitted origin on API reads', function (string $origin): void {
    $this->getJson($this->url, ['Origin' => $origin])
        ->assertOk()
        ->assertJsonPath('data.name', 'gateway-node')
        ->assertHeader('Access-Control-Allow-Origin', $origin)
        ->assertHeaderMissing('Access-Control-Allow-Credentials');
})->with(['https://panel-dev.orbit-panel.test', 'https://panel-dev.orbit-panel.test:443', 'https://gateway-node.orbit']);

it('echoes the private Instance origin on API and MCP preflights', function (string $path, string $method): void {
    $origin = 'https://panel-dev.orbit-panel.test:443';
    $this->options('https://gateway.orbit'.$path, [], ['Origin' => $origin, 'Access-Control-Request-Method' => $method])
        ->assertNoContent()
        ->assertHeader('Access-Control-Allow-Origin', $origin)
        ->assertHeader('Access-Control-Allow-Methods', $method)
        ->assertHeaderMissing('Access-Control-Allow-Credentials');
})->with([['/api/v1/nodes', 'GET'], ['/mcp', 'POST'], ['/mcp/search', 'POST']]);

it('refuses origins outside the exact HTTPS Route origin', function (string $origin): void {
    $this->getJson($this->url, ['Origin' => $origin])
        ->assertForbidden()
        ->assertJsonPath('error.code', 'api.origin_refused')
        ->assertHeaderMissing('Access-Control-Allow-Origin');
})->with([
    'https://unknown.test', 'http://panel-dev.orbit-panel.test', 'https://panel-dev.orbit-panel.test:8443',
    'https://evil-panel-dev.orbit-panel.test', 'https://panel-dev.orbit-panel.test.evil.com',
]);

it('refuses a previously admitted Route as soon as it is removed or made public', function (string $change): void {
    $headers = ['Origin' => 'https://panel-dev.orbit-panel.test'];
    $this->getJson($this->url, $headers)->assertOk();

    match ($change) {
        'removed' => $this->route->delete(),
        'public' => $this->route->update(['publication' => 'public']),
    };

    $this->getJson($this->url, $headers)
        ->assertForbidden()
        ->assertJsonPath('error.code', 'api.origin_refused')
        ->assertHeaderMissing('Access-Control-Allow-Origin');
})->with(['removed', 'public']);

it('refuses a private Route without an Instance target', function (): void {
    $route = Route::query()->create([
        'project_id' => $this->route->project_id, 'node_id' => $this->route->node_id,
        'domain' => 'unassigned.test', 'provenance' => 'explicit', 'publication' => 'private',
    ]);
    $this->getJson($this->url, ['Origin' => 'https://'.$route->domain])
        ->assertForbidden()
        ->assertJsonPath('error.code', 'api.origin_refused');
});

it('requires a WireGuard identity for an admitted Route origin', function (): void {
    $this->withServerVariables(['REMOTE_ADDR' => '192.0.2.1'])
        ->getJson($this->url, ['Origin' => 'https://panel-dev.orbit-panel.test'])
        ->assertForbidden()
        ->assertJsonPath('error.code', 'peer.identity_unknown');
});
