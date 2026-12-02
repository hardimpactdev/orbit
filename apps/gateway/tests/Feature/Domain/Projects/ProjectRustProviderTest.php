<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Projects\ProjectMaintenanceIntent;
use App\Domain\Projects\ProjectRustSettlement;
use App\Models\Operation;
use App\Models\Project;
use App\Models\ProjectInspection;
use App\Models\Task;
use Illuminate\Foundation\Testing\DatabaseTruncation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;

uses(getenv('PROJECT_PROOF_WORKER_SOCKET') === false ? LazilyRefreshDatabase::class : DatabaseTruncation::class);

it('pins the authenticated native result before waking the Project worker', function (string $kind, bool $timeout = false): void {
    Queue::fake();
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $project = new Project([
        'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true,
        'review_and_merge' => true, 'merge_check' => 'Required checks',
    ]);
    $project->forceFill(['id' => 32])->save();
    $head = str_repeat('b', 40);
    $sha = str_repeat('c', 40);
    $pr = 'https://github.com/nckrtl/launch/pull/42';
    if ($kind === 'project.pr_merge') {
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization', 'https://github.com/apps/gate', 'unused'));
        $github = Mockery::mock(GitHubApi::class);
        $github->shouldReceive('repositoryInstallation')->andReturn(7);
        $github->shouldReceive('repositoryReviewsToken')->andReturn('fixture-pr-read');
        $github->shouldReceive('repositoryChecksToken')->andReturn('fixture-check-read');
        $open = new GitHubPullRequest(GitHubPullRequestState::Open, true, 'clean', $head, 'main', headRef: 'topic');
        $merged = new GitHubPullRequest(GitHubPullRequestState::Merged, null, null, $head, 'main', mergeCommitSha: $sha, headRef: 'topic');
        $github->shouldReceive('pullRequest')->times($timeout ? 3 : 2)->andReturn($open, $open, $merged);
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: $head, appSlug: 'github-actions'),
        ]);
        app()->instance(GitHubApi::class, $github);
    }
    $inspection = ProjectInspection::query()->create([
        'project_id' => 32, 'source_commit' => str_repeat('a', 40), 'manifests' => [], 'sources' => [],
        'targets' => [], 'blocked' => [], 'inspected_at' => now(), 'registry_checked_at' => now(),
    ]);
    $group = Task::topLevel()->create([
        'project_id' => 32, 'title' => 'Watch a PR', 'brief' => 'A group without maintenance.',
        'status' => 'todo', 'orchestration' => 'external', 'implementer_model' => 'claude-opus-5-5', 'reviewer_model' => 'claude-opus-5-5',
        'watched_pr_url' => $kind === 'project.observe' ? $pr : null, 'watched_pr_state' => 'open',
    ]);
    $capture = match ($kind) {
        'project.detect' => ['manifests' => ['commit' => $head, 'manifests' => [], 'changed' => [], 'fetch' => '']],
        'project.observe' => ['maintenance' => [
            'project_id' => 32, 'requests' => [], 'resume_group_ids' => [],
            'observations' => [['group_id' => $group->id, 'url' => $pr, 'state' => 'closed', 'head' => $head]],
        ]],
        'project.pr_merge' => ['pr_receipt' => json_encode(['merged' => true, 'sha' => $sha], JSON_THROW_ON_ERROR)],
    };
    $admit = function (bool $worker) use ($kind, $project, $head): Operation {
        if ($kind === 'project.observe') {
            return app(ProjectMaintenanceIntent::class)->start($project, 'observe');
        }
        $url = '/api/v1/projects/'.$project->id;
        $response = $kind === 'project.detect'
            ? $this->postJson($url.'/maintenance/inspect')
            : $this->postJson($url.'/pr-merge', ['pull_request' => 42, 'head_sha' => $head], ['Idempotency-Key' => $worker ? 'merge-worker' : 'merge-stock']);

        return Operation::query()->findOrFail($response->assertAccepted()->json('data.id'));
    };
    if ($timeout) {
        $capture = ['steps' => [
            'Squash on expected head' => ['status' => 'failed', 'exit_code' => 124],
            'Clean up the token' => ['status' => 'succeeded'],
        ]];
    }
    $settle = static function (Operation $operation) use ($capture, $timeout): Operation {
        $operation->update(['state' => [...$operation->state, 'swamp_run_id' => 'fixture-'.$operation->id]]);
        $result = ['run_id' => 'fixture-'.$operation->id, 'status' => $timeout ? 'failed' : 'succeeded', 'result' => $capture,
            'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'native_run' => ['jobs' => [['name' => 'observe', 'steps' => [[
                'name' => 'Read the watched PRs', 'status' => 'succeeded', 'outputs' => ['evidence' => ['previous_index' => null]],
            ]]]]],
        ];

        return app(DirectOperation::class)->projection($operation)->apply($operation, $result);
    };

    $stock = $settle($admit(false));
    expect($stock->status->value)->toBe($timeout ? 'failed' : 'succeeded');
    $inspection->refresh()->update(['source_commit' => str_repeat('a', 40)]);
    $group->refresh()->update(['watched_pr_state' => 'open', 'watched_pr_number' => null]);

    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    config(['orbit.rust_engine_socket' => $socket ?: '/fixture/worker.sock', 'orbit.engine.kinds' => [$kind]]);
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->with(Mockery::type('int'))->andReturnNull();
    app()->instance(MachineBus::class, $bus);
    $operation = $admit(true);
    expect($operation->state[ProjectRustSettlement::Provider])->toBeTrue();
    $operation = $settle($operation);
    $key = str_replace('.', '_', $kind);
    expect($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine'][$key]['operation_id'])->toBe($operation->id)
        ->and($operation->state['project_native_run_id'])->toBe('fixture-'.$operation->id)
        ->and($operation->lock_key)->toBe($kind === 'project.pr_merge' ? 'project:32' : null);

    if ($socket !== false) {
        app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
        expect($operation->refresh()->status->value)->toBe('succeeded')
            ->and($operation->result)->toEqual($timeout ? [
                'pull_request_number' => 42, 'head_sha' => $head, 'merged' => true, 'merge_sha' => $sha,
            ] : $stock->result)
            ->and($operation->lock_key)->toBeNull();
        if ($kind === 'project.detect') {
            expect($inspection->fresh()->source_commit)->toBe($head);
        }
        if ($kind === 'project.observe') {
            expect($group->fresh()->watched_pr_state)->toBe('closed')
                ->and($group->fresh()->watched_pr_number)->toBe(42);
        }
    }
})->with([
    'unchanged Detect' => ['project.detect'],
    'Observe without a findings index' => ['project.observe'],
    'PR merge receipt' => ['project.pr_merge'],
    'PR merge with confirmed timeout readback' => ['project.pr_merge', true],
]);
