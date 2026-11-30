<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Testing\TestResponse;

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

/** A PATCH whose body is sent as written, so a JSON object and a JSON array stay apart. */
function engineComposedPatch(Project $project, string $body): TestResponse
{
    return test()->call('PATCH', '/api/v1/projects/'.$project->id, [], [], [], ['REMOTE_ADDR' => '10.44.0.2', 'CONTENT_TYPE' => 'application/json',
        'HTTP_ACCEPT' => 'application/json'], $body);
}

it('takes a JSON array of distinct allowed kinds, and an empty array clears it', function (): void {
    engineComposedPatch($this->project, '{"engine_composed":["instance.complete"]}')->assertOk()->assertJsonPath('data.engine_composed', ['instance.complete']);
    engineComposedPatch($this->project, '{"engine_composed":[]}')->assertOk()->assertJsonPath('data.engine_composed', []);
    expect($this->project->refresh()->engine_composed)->toBe([]);
});

it('refuses every other value with validation.failed and leaves the Project as it was', function (string $body): void {
    $this->project->update(['engine_composed' => ['instance.finalize']]);

    engineComposedPatch($this->project, $body)->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed');
    expect($this->project->refresh()->engine_composed)->toBe(['instance.finalize']);
})->with([
    'an empty object' => ['{"engine_composed":{}}'],
    'an object keyed 0' => ['{"engine_composed":{"0":"instance.create"}}'],
    'an object keyed by kind' => ['{"engine_composed":{"a":"instance.create"}}'],
    'an empty string' => ['{"engine_composed":""}'],
    'a blank entry' => ['{"engine_composed":[""]}'],
    'a whitespace entry' => ['{"engine_composed":[" "]}'],
    'a padded kind' => ['{"engine_composed":[" instance.create"]}'],
    'a string' => ['{"engine_composed":"instance.create"}'],
    'a number' => ['{"engine_composed":1}'],
    'a boolean' => ['{"engine_composed":true}'],
    'null' => ['{"engine_composed":null}'],
    'a nested list' => ['{"engine_composed":[["instance.create"]]}'],
    'a repeated kind' => ['{"engine_composed":["instance.create","instance.create"]}'],
    'an unknown kind' => ['{"engine_composed":["instance.create","instance.destroy"]}'],
    'a followed kind' => ['{"engine_composed":["instance.fleet"]}'],
]);
