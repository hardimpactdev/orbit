<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    $this->project = Project::query()->create(['name' => 'app', 'slug' => 'app', 'repository_url' => 'https://github.com/example/app.git', 'default_branch' => 'main', 'root' => 'public']);
});

it('starts every Project dark and shows the member in project:show', function (): void {
    expect($this->project->refresh()->engine_composed)->toBe([]);
    $this->getJson('/api/v1/projects/'.$this->project->id)->assertOk()->assertJsonPath('data.engine_composed', []);
});

it('enables composed kinds with project:update and clears them with an empty list', function (): void {
    $this->patchJson('/api/v1/projects/'.$this->project->id, ['engine_composed' => ['instance.create', 'instance.finalize']])
        ->assertOk()->assertJsonPath('data.engine_composed', ['instance.create', 'instance.finalize']);
    expect($this->project->refresh()->engine_composed)->toBe(['instance.create', 'instance.finalize']);
    $this->getJson('/api/v1/projects/'.$this->project->id)->assertJsonPath('data.engine_composed', ['instance.create', 'instance.finalize']);

    $this->patchJson('/api/v1/projects/'.$this->project->id, ['engine_composed' => []])->assertOk()->assertJsonPath('data.engine_composed', []);
    expect($this->project->refresh()->engine_composed)->toBe([]);
});

it('refuses a kind with no composed plan, a repeated kind, and a value that is no list', function (mixed $value, string $field): void {
    $this->patchJson('/api/v1/projects/'.$this->project->id, ['engine_composed' => $value])
        ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')->assertJsonStructure(['error' => ['details' => [$field]]]);
    expect($this->project->refresh()->engine_composed)->toBe([]);
})->with([
    'an unknown kind' => [['instance.create', 'instance.destroy'], 'engine_composed.1'],
    'a followed kind' => [['instance.fleet'], 'engine_composed.0'],
    'a repeated kind' => [['instance.create', 'instance.create'], 'engine_composed.1'],
    'a string' => ['instance.create', 'engine_composed'],
    'an object' => [['a' => 'instance.create'], 'engine_composed'],
]);
