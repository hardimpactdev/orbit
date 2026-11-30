<?php

declare(strict_types=1);

use App\Actions\Instances\StartInstanceDeployAction;
use App\Domain\Instances\InstanceAgentInstructions;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectSourceReader;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Operation;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\Documents\Models\ProjectDocumentEntry;
use Orbit\Extensions\Documents\Models\ProjectDocumentUpload;
use Orbit\Extensions\Documents\Models\ProjectDocumentVersion;

require_once __DIR__.'/AgentInstructionsHelpers.php';

// A change to a Project's agent instructions updates its container default and retakes the seed, which every new copy inherits
// (docs/reference/development-containers.md#agent-instructions).
uses(RefreshDatabase::class);

beforeEach(fn () => instructionsDatabase($this));

afterEach(fn () => instructionsDatabaseClosed($this));

/** The default's seed commit as the source reads it, a Laravel app on PHP 8.5. */
function refreshedSource(int $times = 1): void
{
    $file = static fn (string $content): array => ['mode' => '100644', 'object' => str_repeat('d', 40), 'content' => $content];
    test()->mock(ProjectSourceReader::class)->shouldReceive('read')->times($times)->andReturn(['head' => str_repeat('c', 40), 'files' => [
        '.env.example' => $file("APP_NAME=tool\n"), 'composer.json' => $file('{"require":{"php":"^8.5","laravel/framework":"^13.0"}}'), 'artisan' => $file('entry')]]);
}

/** The AGENTS.md content that a deployment of the default places in its seed. */
function seededAgents(Operation $deploy): string
{
    return collect($deploy->input['deployment']['container']['seed_files'])->firstWhere('folder.path', InstanceAgentInstructions::Folder)['folder']['files'][0]['content'];
}

it('queues the default\'s refresh for a change in the Project\'s Documents', function (): void {
    $default = instructedDefault();
    Queue::fake();

    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "Run the tests.\n");

    Queue::assertPushed(RefreshDefaultAgentInstructions::class, static fn (RefreshDefaultAgentInstructions $job): bool => $job->projectId === $default->project_id);
});

it('deploys the default at its seed commit when the instructions differ from its seed, and not again once its seed holds them', function (): void {
    $default = instructedDefault();
    $this->freezeTime();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    refreshedSource(2);

    (new RefreshDefaultAgentInstructions($default->project_id))->handle(app(InstanceContainer::class), app(StartInstanceDeployAction::class));
    $first = Operation::query()->where('kind', 'instance.deploy')->sole();
    expect($first->triggered_by)->toBe(RefreshDefaultAgentInstructions::Trigger)
        ->and($first->input['commit'])->toBe(str_repeat('c', 40))
        ->and(seededAgents($first))->toEndWith(InstanceAgentInstructions::ProjectHeading."\n\nFirst.\n");

    // The seed holds this version: the next run deploys nothing.
    $first->forceFill(['status' => OperationStatus::Succeeded, 'lock_key' => null])->save();
    (new RefreshDefaultAgentInstructions($default->project_id))->handle(app(InstanceContainer::class), app(StartInstanceDeployAction::class));
    expect(Operation::query()->where('kind', 'instance.deploy')->count())->toBe(1);

    // A new version of AGENTS.md: the default is deployed again, and its seed gets the new text.
    $entry = ProjectDocumentEntry::query()->where('project_id', $default->project_id)->where('name', 'AGENTS.md')->sole();
    $key = "documents/{$entry->id}/2";
    $upload = ProjectDocumentUpload::query()->create(['project_id' => $default->project_id, 'entry_id' => $entry->id, 'storage_key' => $key, 'state' => 'published']);
    $version = ProjectDocumentVersion::query()->create(['entry_id' => $entry->id, 'upload_id' => $upload->id, 'number' => 2, 'media_type' => 'text/markdown',
        'size_bytes' => 8, 'sha256' => hash('sha256', "Second.\n"), 'storage_key' => $key]);
    $this->bodies[$key] = "Second.\n";
    $entry->update(['current_version_id' => $version->id, 'revision' => 2]);

    (new RefreshDefaultAgentInstructions($default->project_id))->handle(app(InstanceContainer::class), app(StartInstanceDeployAction::class));
    $second = Operation::query()->where('kind', 'instance.deploy')->orderByDesc('id')->first();
    expect($second->id)->not->toBe($first->id)
        ->and(seededAgents($second))->toEndWith(InstanceAgentInstructions::ProjectHeading."\n\nSecond.\n");
});

it('does nothing for a Project without a container default with a seed', function (): void {
    $default = instructedDefault();
    $default->runtime()->update(['seed_commit' => null]);
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");

    (new RefreshDefaultAgentInstructions($default->project_id))->handle(app(InstanceContainer::class), app(StartInstanceDeployAction::class));

    expect(Operation::query()->where('kind', 'instance.deploy')->exists())->toBeFalse();
});
