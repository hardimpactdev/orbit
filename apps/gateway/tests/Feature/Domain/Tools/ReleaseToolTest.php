<?php

declare(strict_types=1);

use App\Actions\Tools\ManageToolPolicyAction;
use App\Actions\Tools\StartToolConvergeAction;
use App\Actions\Tools\StartToolOperationAction;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationStartRefusal;
use App\Domain\Operations\OperationStatus;
use App\Domain\RoutedClients\RoutedClientProfile;
use App\Domain\RoutedClients\RoutedClientTools;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Tools\ReleaseToolProjection;
use App\Domain\Tools\ToolConvergeProjection;
use App\Domain\Tools\ToolOperation;
use App\Domain\Tools\ToolOperationException;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\MachineSoftware\FolderPin;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    SwampNodeFixture::ensure();
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'agent', 'public_ssh_host' => '192.0.2.70',
        'wireguard_ip' => '10.44.0.70', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:agent', 'ssh_host_key_type' => 'ssh-ed25519',
        'ssh_host_key' => 'agent-key', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
});

/** The recipe's current agent-folder pin of agy: the release every test here installs. */
function agyPin(): FolderPin
{
    return app(CurrentRecipe::class)->currentRecipe()->instances->agent['antigravity'];
}

function releaseToolRun(Operation $operation, string $status, array $result): void
{
    $operation->update(['state' => ['swamp_run_id' => 'fixture']]);
    app(ReleaseToolProjection::class)->apply($operation, ['run_id' => 'fixture', 'status' => $status, 'started_at' => now()->toAtomString(),
        'finished_at' => now()->toAtomString(), 'result' => $result]);
}

it('installs a release Tool at the recipe pin through its own phase and records the version it links to', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);

    expect($operation->kind)->toBe('tool.release')
        ->and($operation->input)->toMatchArray(['verb' => 'install', 'manager' => 'release', 'package' => 'antigravity', 'desired_version' => agyPin()->version])
        ->and(app(ReleaseToolProjection::class)->input($operation)['intent'])->toHaveKeys(['node_id', 'verb', 'package', 'desired_version', 'release', 'ssh'])
        ->and(app(ReleaseToolProjection::class)->input($operation)['intent']['release']['checksum'])->toBe('sha256:'.agyPin()->artifact->digest);

    releaseToolRun($operation, 'succeeded', ['outcome' => 'installed', 'installed_version' => agyPin()->version, 'error_code' => null]);
    $tool = Tool::query()->where('package', 'antigravity')->sole();

    expect([$tool->status, $tool->installed_version, $tool->owned])->toBe([ToolStatus::Installed, agyPin()->version, true]);
});

it('records a failed release run on its Tool with its code', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);

    releaseToolRun($operation, 'failed', ['outcome' => 'failed', 'installed_version' => null, 'error_code' => 'tool.release_checksum_mismatch']);
    $tool = Tool::query()->where('package', 'antigravity')->sole();

    expect([$tool->status, $tool->error_code])->toBe([ToolStatus::Failed, 'tool.release_checksum_mismatch']);
});

it('refuses another version than the pin, the Conn Server and a package the recipe does not pin', function (): void {
    $install = fn (string $package, ?string $version = null) => fn () => app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', $package, null, version: $version);

    expect($install('antigravity', '1.0.0'))->toThrow(ToolOperationException::class, 'recipe pins')
        ->and($install('conn-server'))->toThrow(ToolOperationException::class)
        ->and($install('not-a-pin'))->toThrow(ToolOperationException::class);
});

it('hands a release Tool that failed its install to its own phase again from the Tool converge', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);
    releaseToolRun($operation, 'failed', ['outcome' => 'failed', 'installed_version' => null, 'error_code' => 'tool.release_download_failed']);

    $converge = app(StartToolConvergeAction::class)->execute($this->node, 'request-1');

    $retry = Operation::query()->where('kind', 'tool.release')->whereKeyNot($operation->id)->sole();
    expect($retry->input)->toMatchArray(['verb' => 'install', 'package' => 'antigravity', 'desired_version' => agyPin()->version])
        ->and($converge->kind)->toBe('tool.converge')
        ->and($converge->result['release_operations'])->toBe([$retry->id])
        ->and($converge->input['tools'] ?? [])->toBe([]);
});

it('answers a repeated tool:install of a release Tool with the same tool.release receipt', function (): void {
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'macbook', 'status' => 'active', 'platform' => 'macos',
        'wireguard_ip' => '10.44.1.20', 'public_ssh_host' => '10.44.1.20', 'user' => 'nick']));
    $caller->accessibleNodes()->attach($this->node->id);
    $install = fn () => $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
        ->postJson('/api/v1/tools', ['node_id' => $this->node->id, 'manager' => 'release', 'package' => 'antigravity'], ['Idempotency-Key' => 'agy-1'])
        ->assertAccepted();

    $first = $install()->json('data');
    $second = $install()->json('data');

    expect([$first['kind'], $second['id']])->toBe(['tool.release', $first['id']])
        ->and(Operation::query()->where('kind', 'tool.release')->count())->toBe(1);
});

it('keeps the Idempotency-Key of a release Tool install apart from the same key on its removal', function (): void {
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'macbook', 'status' => 'active', 'platform' => 'macos',
        'wireguard_ip' => '10.44.1.20', 'public_ssh_host' => '10.44.1.20', 'user' => 'nick']));
    $caller->accessibleNodes()->attach($this->node->id);
    $as = fn () => $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip]);
    $install = $as()->postJson('/api/v1/tools', ['node_id' => $this->node->id, 'manager' => 'release', 'package' => 'antigravity'], ['Idempotency-Key' => 'agy-1'])
        ->assertAccepted()->json('data');
    releaseToolRun(Operation::query()->findOrFail($install['id']), 'succeeded', ['outcome' => 'installed', 'installed_version' => agyPin()->version, 'error_code' => null]);
    $tool = Tool::query()->where('package', 'antigravity')->sole();

    $remove = $as()->deleteJson('/api/v1/tools/'.$tool->id, [], ['Idempotency-Key' => 'agy-1'])->assertAccepted()->json('data');
    $again = $as()->deleteJson('/api/v1/tools/'.$tool->id, [], ['Idempotency-Key' => 'agy-1'])->assertAccepted()->json('data');

    expect($remove['id'])->not->toBe($install['id'])
        ->and(Operation::query()->findOrFail($remove['id'])->input['verb'])->toBe('remove')
        ->and($again['id'])->toBe($remove['id']);
});

it('admits a converge that selects a failed release Tool beside an apt Tool and names its release run in the receipt', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);
    releaseToolRun($operation, 'failed', ['outcome' => 'failed', 'installed_version' => null, 'error_code' => 'tool.release_download_failed']);
    $release = Tool::query()->where('package', 'antigravity')->sole();
    $apt = ToolManagerRecord::query()->firstOrCreate(['node_id' => $this->node->id, 'name' => 'apt'], ['status' => 'active']);
    $tree = Tool::query()->create(['node_id' => $this->node->id, 'tool_manager_id' => $apt->id, 'package' => 'tree',
        'desired_version' => null, 'installed_version' => '1.0-1', 'status' => 'installed', 'owned' => true]);

    $converge = app(StartToolConvergeAction::class)->execute($this->node, 'request-1', [$tree->id, $release->id]);

    $retry = Operation::query()->where('kind', 'tool.release')->whereKeyNot($operation->id)->sole();
    expect(array_column($converge->input['intent']['tools'], 'id'))->toBe([$tree->id])
        ->and($converge->input['release_operations'])->toBe([$retry->id]);

    $converge->update(['state' => ['swamp_run_id' => 'fixture']]);
    $done = app(ToolConvergeProjection::class)->apply($converge, ['run_id' => 'fixture', 'status' => 'succeeded', 'started_at' => now()->toAtomString(),
        'finished_at' => now()->toAtomString(), 'result' => ['succeeded' => true, 'changed' => 0, 'cleanup_complete' => true,
            'tools' => [['id' => $tree->id, 'status' => 'installed', 'installed_version' => '1.0-1', 'error_code' => null]]]]);
    expect($done->result)->toMatchArray(['outcome' => 'applied', 'release_operations' => [$retry->id]]);
});

function agyProfile(): RoutedClientProfile
{
    return new RoutedClientProfile('http://10.44.0.3:8317', 'ai_router.client_key', ['antigravity'],
        [['tool' => 'antigravity', 'bin' => 'agy', 'path' => '/opt/orbit-clients/bin/agy', 'manager' => 'release', 'package' => 'antigravity', 'version' => agyPin()->version]], [], []);
}

it('retries a failed CLI install from the client converge and waits for it to be verified', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);
    releaseToolRun($operation, 'failed', ['outcome' => 'failed', 'installed_version' => null, 'error_code' => 'tool.release_download_failed']);

    $first = app(RoutedClientTools::class)->converge($this->node, agyProfile());
    $second = app(RoutedClientTools::class)->converge($this->node, agyProfile());
    $retry = Operation::query()->where('kind', 'tool.release')->whereKeyNot($operation->id)->sole();
    releaseToolRun($retry, 'succeeded', ['outcome' => 'installed', 'installed_version' => agyPin()->version, 'error_code' => null]);
    $third = app(RoutedClientTools::class)->converge($this->node, agyProfile());

    expect($first['started'])->toBe(['agy'])
        ->and($second)->toBe(['started' => [], 'busy' => ['agy'], 'waiting' => [], 'conflicts' => []])
        ->and($third)->toBe(['started' => [], 'busy' => [], 'waiting' => [], 'conflicts' => []]);
});

it('fails the Tool of a release start that Swamp refused, so the client converge starts it again', function (): void {
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);
    // What StartSwampRun does with a start Swamp refused before any run existed: the Operation fails, and its projection closes the
    // admission records.
    $operation->update(['status' => OperationStatus::Failed, 'error_code' => 'swamp.start_refused', 'finished_at' => now(), 'lock_key' => null]);
    $projection = app(DirectOperation::class)->projection($operation);
    if ($projection instanceof DirectOperationStartRefusal) {
        $projection->refused($operation->refresh());
    }
    $tool = Tool::query()->where('package', 'antigravity')->sole();

    expect([$tool->status, $tool->failed_operation, $tool->error_code])->toBe([ToolStatus::Failed, ToolOperation::Install, 'swamp.start_refused'])
        ->and(app(RoutedClientTools::class)->converge($this->node, agyProfile())['started'])->toBe(['agy'])
        ->and(Operation::query()->where('kind', 'tool.release')->whereKeyNot($operation->id)->count())->toBe(1);
});

it('names no version of its own in file mode, where the catalog sets it', function (): void {
    $path = TestOrbitHome::scratch('tools.yaml');
    File::ensureDirectoryExists(dirname($path));
    file_put_contents($path, json_encode(['schema' => 1, 'repositories' => [], 'packages' => [['manager' => 'release', 'package' => 'antigravity', 'version' => agyPin()->version]]], JSON_THROW_ON_ERROR));
    app(ManageToolPolicyAction::class)->change('file', $path);

    $result = app(RoutedClientTools::class)->converge($this->node, agyProfile());

    expect($result['started'])->toBe(['agy'])
        ->and(Operation::query()->where('kind', 'tool.release')->sole()->input['desired_version'])->toBe(agyPin()->version);
});

it('updates a CLI to the file catalog version and reports a catalog that names another version than the recipe', function (): void {
    $path = TestOrbitHome::scratch('tools.yaml');
    File::ensureDirectoryExists(dirname($path));
    $catalog = fn (string $version) => file_put_contents($path, json_encode(['schema' => 1, 'repositories' => [],
        'packages' => [['manager' => 'release', 'package' => 'antigravity', 'version' => $version]]], JSON_THROW_ON_ERROR));
    $catalog(agyPin()->version);
    app(ManageToolPolicyAction::class)->change('file', $path);
    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);
    releaseToolRun($operation, 'succeeded', ['outcome' => 'installed', 'installed_version' => agyPin()->version, 'error_code' => null]);
    Tool::query()->where('package', 'antigravity')->update(['installed_version' => '1.5.12', 'desired_version' => '1.5.12']);

    $result = app(RoutedClientTools::class)->converge($this->node, agyProfile());
    $update = Operation::query()->where('kind', 'tool.release')->whereKeyNot($operation->id)->sole();
    expect($result['started'])->toBe(['agy'])->and($update->input)->toMatchArray(['verb' => 'update', 'desired_version' => agyPin()->version]);

    $update->update(['status' => 'succeeded', 'lock_key' => null]);
    $catalog('1.5.12');
    app(ManageToolPolicyAction::class)->change('file', $path);
    $conflict = app(RoutedClientTools::class)->converge($this->node, agyProfile());

    expect([$conflict['started'], $conflict['conflicts']])->toBe([[], ['agy']])
        ->and(Operation::query()->where('kind', 'tool.release')->count())->toBe(2);
});

it('installs claude and codex as release Tools from the agent folder pins the containers run, with their SHA-512 checksums', function (): void {
    $agent = app(CurrentRecipe::class)->currentRecipe()->instances->agent;
    foreach (['claude-code' => 'claude', 'codex' => 'codex'] as $package => $bin) {
        $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', $package, null);
        $release = app(ReleaseToolProjection::class)->input($operation)['intent']['release'];

        expect($operation->kind)->toBe('tool.release')
            ->and($release)->toMatchArray(['url' => $agent[$package]->artifact->location, 'checksum' => 'sha512:'.$agent[$package]->artifact->digest,
                'bin' => $bin, 'source' => $agent[$package]->bin[$bin], 'link' => '/opt/orbit-clients/bin/'.$bin]);
        Operation::query()->whereKey($operation->id)->update(['status' => 'succeeded', 'lock_key' => null]);
    }
});
