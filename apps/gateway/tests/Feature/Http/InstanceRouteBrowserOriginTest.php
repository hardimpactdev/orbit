<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway-node', 'platform' => 'linux', 'status' => 'active', 'tld' => 'orbit-panel.test',
        'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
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

it('refuses explicit private Instance Routes outside exclusively private DNS zones', function (string $domain, string $nodeTld): void {
    $this->route->node->update(['tld' => $nodeTld]);
    $route = Route::query()->create([
        'project_id' => $this->route->project_id, 'node_id' => $this->route->node_id,
        'domain' => $domain, 'web_root' => 'panel', 'provenance' => 'explicit', 'publication' => 'private',
    ]);
    $route->targets()->create(['instance_id' => $this->route->targets()->sole()->instance_id, 'position' => 0]);
    $route->update(['status' => 'active']);

    $this->getJson($this->url, ['Origin' => 'https://'.$domain])
        ->assertForbidden()
        ->assertJsonPath('error.code', 'api.origin_refused')
        ->assertHeaderMissing('Access-Control-Allow-Origin');
})->with([
    'public hostname with an exact split-DNS record' => ['panel.example.com', 'orbit-panel.test'],
    'publicly registrable zone configured on a Node' => ['panel.example.com', 'example.com'],
    'public TLD configured as a development zone' => ['panel.dev', 'dev'],
    'outside the configured private zone at a label boundary' => ['panel.evil-orbit-panel.test', 'orbit-panel.test'],
]);

it('admits a private Instance Route in a zone served by a Cluster Router', function (): void {
    $cluster = Cluster::query()->create(['name' => 'dev', 'state' => 'active', 'tld' => 'test']);
    $node = $this->route->node;
    $node->update(['tld' => null, 'cluster_id' => $cluster->id]);
    $node->roles()->create(['role' => RoleName::Router, 'cluster_id' => $cluster->id, 'status' => 'active']);

    $origin = 'https://panel-dev.orbit-panel.test';
    $this->getJson($this->url, ['Origin' => $origin])->assertOk()->assertHeader('Access-Control-Allow-Origin', $origin);
});

it('revokes an origin within a minute of withdrawing its DNS zone', function (): void {
    $headers = ['Origin' => 'https://panel-dev.orbit-panel.test'];
    $this->getJson($this->url, $headers)->assertOk();

    $this->route->node->update(['tld' => 'other.test']);
    $this->travel(60)->seconds();
    $this->getJson($this->url, $headers)
        ->assertForbidden()
        ->assertJsonPath('error.code', 'api.origin_refused');
});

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
        'domain' => 'unassigned.orbit-panel.test', 'provenance' => 'explicit', 'publication' => 'private',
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
