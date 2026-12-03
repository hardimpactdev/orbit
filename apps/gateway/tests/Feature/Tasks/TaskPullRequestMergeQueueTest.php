<?php

declare(strict_types=1);

use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\ExpireOperationAction;
use App\Actions\Tasks\StartTaskPullRequestStepAction;
use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubMergeQueueEntry;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubReview;
use App\Domain\GitHub\GitHubReviewState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskOrchestration;
use App\Domain\Tasks\TaskPullRequestMergeProjection;
use App\Infrastructure\GitHub\HttpGitHubApi;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Models\TaskPullRequestMergeQueue;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;
use Mockery\MockInterface;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

const MQ_HEAD = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
const MQ_MOVED_HEAD = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
const MQ_MERGE_SHA = 'cccccccccccccccccccccccccccccccccccccccc';

beforeEach(function (): void {
    SwampNodeFixture::ensure();
    app(TaskExtensionState::class)->enable();
    config(['task_pull_requests.reviewer' => 'reviewer-bot']);
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(
        4242,
        'gate',
        'gate',
        'example',
        'organization',
        'https://github.com/apps/gate',
        'unused',
    ));
});

/** Open external non-copy group with a published PR eligible under today's public guard. */
function mqExternalGroup(string $defaultBranch = 'main', int $prNumber = 42): Task
{
    $project = Project::query()->create([
        'name' => 'Trial',
        'slug' => 'trial-'.Str::lower(Str::random(6)),
        'repository_url' => 'https://github.com/example/trial.git',
        'default_branch' => $defaultBranch,
        'review_and_merge' => true,
        'merge_check' => 'Required checks',
        'source_access' => 'github_app',
    ]);

    return Task::query()->create([
        'project_id' => $project->id,
        'title' => 'External group',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Running,
        'orchestration' => TaskOrchestration::External,
        'pr_url' => "https://github.com/example/trial/pull/{$prNumber}",
        'watched_pr_url' => "https://github.com/example/trial/pull/{$prNumber}",
        'watched_pr_number' => $prNumber,
        'watched_pr_state' => 'open',
    ]);
}

function mqBindGitHub(Closure $configure): void
{
    app()->instance(GitHubApi::class, Mockery::mock(GitHubApi::class, function (MockInterface $github) use ($configure): void {
        $github->shouldReceive('repositoryInstallation')->andReturn(7);
        $github->shouldReceive('repositoryReviewsToken')->andReturn('reviews-token');
        $github->shouldReceive('repositoryChecksToken')->andReturn('checks-token');
        $github->shouldReceive('repositoryMetadataToken')->andReturn('metadata-token');
        $configure($github);
    }));
}

function mqApprovedOpenPr(string $baseRef = 'release/2026', string $head = MQ_HEAD): GitHubPullRequest
{
    return new GitHubPullRequest(
        state: GitHubPullRequestState::Open,
        mergeable: true,
        mergeableState: 'clean',
        headSha: $head,
        baseRef: $baseRef,
        draft: false,
        authorLogin: 'author',
        fromFork: false,
        headRef: 'feature/queue-test',
    );
}

function mqCode(Closure $call): ?string
{
    try {
        $call();

        return null;
    } catch (ResourceOperationException $exception) {
        return $exception->errorCode;
    }
}

it('admits an enqueue on a non-default base branch requiring a SQUASH merge queue and keeps the Operation pending on enqueue receipt', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 42);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')
            ->with('metadata-token', Mockery::type(GitHubRepository::class), 'release/2026')
            ->once()
            ->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    expect($operation->kind)->toBe(OperationKinds::TasksPrMerge)
        ->and($operation->input['merge_mode'])->toBe('enqueue')
        ->and($operation->input['base_ref'])->toBe('release/2026')
        ->and($operation->input['head_sha'])->toBe(MQ_HEAD);

    $record = TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole();
    expect($record->repository)->toBe('example/trial')
        ->and($record->pr_number)->toBe(42)
        ->and($record->head_sha)->toBe(MQ_HEAD)
        ->and($record->base_ref)->toBe('release/2026')
        ->and($record->status)->toBe(TaskPullRequestMergeQueue::Pending);

    // Projecting an enqueue receipt keeps the Operation waiting (not succeeded) and records queue_entry_id.
    $operation->update(['state' => ['swamp_run_id' => 'run-enqueue-1']]);
    $projected = app(TaskPullRequestMergeProjection::class)->apply($operation->refresh(), [
        'run_id' => 'run-enqueue-1',
        'status' => OperationStatus::Succeeded->value,
        'started_at' => '2026-12-02T23:00:00Z',
        'finished_at' => '2026-12-02T23:00:05Z',
        'result' => [
            'pr_receipt' => json_encode([
                'queued' => true,
                'head_sha' => MQ_HEAD,
                'queue_entry_id' => 'MQE_123',
                'queue_state' => 'QUEUED',
            ], JSON_THROW_ON_ERROR),
        ],
    ]);

    expect($projected->status)->toBe(OperationStatus::Waiting)
        ->and($projected->finished_at)->toBeNull()
        ->and($projected->result['merged'])->toBeFalse()
        ->and($projected->result['queued'])->toBeTrue()
        ->and($projected->result['queue_entry_id'])->toBe('MQE_123')
        ->and($record->refresh()->queue_entry_id)->toBe('MQE_123')
        ->and($record->status)->toBe(TaskPullRequestMergeQueue::Pending);
});

it('admits direct squash when effective rulesets confirm no merge queue rule', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 43);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'main'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')
            ->with('metadata-token', Mockery::type(GitHubRepository::class), 'main')
            ->once()
            ->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    expect($operation->input['merge_mode'])->toBe('squash')
        ->and(TaskPullRequestMergeQueue::query()->count())->toBe(0);

    $operation->update(['state' => ['swamp_run_id' => 'run-squash-1']]);
    $projected = app(TaskPullRequestMergeProjection::class)->apply($operation->refresh(), [
        'run_id' => 'run-squash-1',
        'status' => OperationStatus::Succeeded->value,
        'started_at' => '2026-12-02T23:00:00Z',
        'finished_at' => '2026-12-02T23:00:05Z',
        'result' => [
            'pr_receipt' => json_encode(['merged' => true, 'sha' => MQ_MERGE_SHA], JSON_THROW_ON_ERROR),
        ],
    ]);

    expect($projected->status)->toBe(OperationStatus::Succeeded)
        ->and($projected->result['merged'])->toBeTrue()
        ->and($projected->result['merge_sha'])->toBe(MQ_MERGE_SHA);
});

it('refuses both writes when rulesets or merge queue are unreadable and never defaults to direct merge', function (bool $failRules, ?string $method): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 44);
    mqBindGitHub(function (MockInterface $github) use ($failRules, $method): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        if ($failRules) {
            $github->shouldReceive('branchMergeQueueMethod')->once()->andThrow(GitHubApiException::unavailable());
        } else {
            $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn($method);
            if ($method === 'SQUASH') {
                $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andThrow(GitHubApiException::unavailable());
            }
        }
    });

    $expectedCode = $method === 'MERGE' ? 'tasks_pr.merge_queue_unsupported' : 'tasks_pr.github_unreadable';

    expect(mqCode(fn () => app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid())))->toBe($expectedCode)
        ->and(Operation::query()->where('kind', OperationKinds::TasksPrMerge)->count())->toBe(0)
        ->and(TaskPullRequestMergeQueue::query()->count())->toBe(0);
})->with([
    'unreadable ruleset' => [true, null],
    'unreadable queue entry' => [false, 'SQUASH'],
    'non-SQUASH merge queue' => [false, 'MERGE'],
]);

it('reconciles a lost enqueue response across restart without issuing a second enqueue when still queued on the admitted head', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 45);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $first = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    // Simulate lost response + Gateway restart: forget resolved singletons and rebind GitHub showing entry still queued.
    app()->forgetInstance(StartTaskPullRequestStepAction::class);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', MQ_HEAD, 1, 'MQE_45'));
        $github->shouldNotReceive('branchMergeQueueMethod', 'checkRuns', 'reviews');
    });

    $replayed = app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_HEAD, 'test', (string) Str::uuid());

    expect($replayed->id)->toBe($first->id)
        ->and($replayed->status)->toBe(OperationStatus::Waiting)
        ->and($replayed->result['queued'])->toBeTrue()
        ->and($replayed->result['merged'])->toBeFalse()
        ->and(Operation::query()->where('kind', OperationKinds::TasksPrMerge)->count())->toBe(1);
});

it('distinguishes removal while still unmerged and refuses moved heads without authorizing direct merge or completion', function (string $scenario, GitHubPullRequest $pull, ?GitHubMergeQueueEntry $entry, string $expectedCode, string $expectedQueueStatus): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 46);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $first = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    if ($scenario === 'removed') {
        $first->update(['status' => OperationStatus::Waiting]);
        TaskPullRequestMergeQueue::query()->where('operation_id', $first->id)->update(['queue_entry_id' => 'MQE_46']);
    }

    mqBindGitHub(function (MockInterface $github) use ($pull, $entry, $scenario): void {
        $github->shouldReceive('pullRequest')->times($scenario === 'removed' ? 2 : 1)->andReturn($pull);
        if ($pull->state === GitHubPullRequestState::Open && $pull->headSha === MQ_HEAD) {
            $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn($entry);
        }
    });

    expect(mqCode(fn () => app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_HEAD, 'test', (string) Str::uuid())))->toBe($expectedCode);

    $first->refresh();
    $record = TaskPullRequestMergeQueue::query()->where('operation_id', $first->id)->sole();

    expect($first->status)->toBe(OperationStatus::Failed)
        ->and($first->error_code)->toBe($expectedCode)
        ->and($record->status)->toBe($expectedQueueStatus)
        ->and(Operation::query()->where('kind', OperationKinds::TasksPrMerge)->count())->toBe(1);
})->with([
    'removed unmerged' => ['removed', mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD), null, 'tasks_pr.merge_queue_removed', TaskPullRequestMergeQueue::Removed],
    'moved head while open' => ['moved_open', mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_MOVED_HEAD), null, 'tasks_pr.head_moved', TaskPullRequestMergeQueue::HeadMoved],
    'merged on different head' => ['moved_merged', new GitHubPullRequest(GitHubPullRequestState::Merged, null, null, MQ_MOVED_HEAD, 'release/2026', mergeCommitSha: MQ_MERGE_SHA), null, 'tasks_pr.head_moved', TaskPullRequestMergeQueue::HeadMoved],
]);

it('reconciles a confirmed merge before cached idempotency replay can hide it', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 47);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $idempotency = app(OperationIdempotency::class);
    $first = $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-47', 'fp-47', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid()));

    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(new GitHubPullRequest(
            state: GitHubPullRequestState::Merged,
            mergeable: null,
            mergeableState: null,
            headSha: MQ_HEAD,
            baseRef: 'release/2026',
            mergeCommitSha: MQ_MERGE_SHA,
        ));
    });

    $replayed = $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-47', 'fp-47', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_HEAD, 'test', (string) Str::uuid()));

    expect($replayed->id)->toBe($first->id)
        ->and($replayed->status)->toBe(OperationStatus::Succeeded)
        ->and($replayed->result['merged'])->toBeTrue()
        ->and($replayed->result['merge_sha'])->toBe(MQ_MERGE_SHA);
});

it('schedules the Gateway merge-queue poll and records confirmed merge completion exactly once across restart without another enqueue', function (): void {
    expect(Artisan::call('schedule:list'))->toBe(0);
    expect(Artisan::output())->toContain('task:pr-merge-queue-poll');

    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 48);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026'));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/42#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    // Simulate Gateway restart: no further merge or enqueue request is sent.
    app()->forgetInstance(StartTaskPullRequestStepAction::class);

    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(new GitHubPullRequest(
            state: GitHubPullRequestState::Merged,
            mergeable: null,
            mergeableState: null,
            headSha: MQ_HEAD,
            baseRef: 'release/2026',
            mergeCommitSha: MQ_MERGE_SHA,
        ));
        $github->shouldNotReceive('branchMergeQueueMethod', 'pullRequestMergeQueueEntry', 'checkRuns', 'reviews');
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);
    $firstOutput = json_decode(trim(Artisan::output()), true, flags: JSON_THROW_ON_ERROR);
    expect($firstOutput['entries'])->toBe([
        ['operation' => $operation->id, 'pr_number' => 48, 'status' => TaskPullRequestMergeQueue::Merged],
    ]);

    $operation->refresh();
    $finishedAt = $operation->finished_at?->toIso8601String();
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result['merged'])->toBeTrue()
        ->and($operation->result['merge_sha'])->toBe(MQ_MERGE_SHA)
        ->and(Operation::query()->where('kind', OperationKinds::TasksPrMerge)->count())->toBe(1);

    // Second poll is a no-op: completion was recorded exactly once.
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldNotReceive('pullRequest', 'pullRequestMergeQueueEntry', 'branchMergeQueueMethod');
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);
    $secondOutput = json_decode(trim(Artisan::output()), true, flags: JSON_THROW_ON_ERROR);
    expect($secondOutput['entries'])->toBe([])
        ->and($operation->refresh()->finished_at?->toIso8601String())->toBe($finishedAt);
});

it('reads effective branch merge-queue rulesets and GraphQL mergeQueueEntry in HttpGitHubApi', function (): void {
    $repo = GitHubRepository::fromOrigin('https://github.com/example/trial.git');
    assert($repo instanceof GitHubRepository);
    Http::fake([
        'https://api.github.com/repos/example/trial/rules/branches/release%2F2026*' => Http::response([
            ['type' => 'merge_queue', 'parameters' => ['merge_method' => 'SQUASH']],
        ], 200),
        'https://api.github.com/repos/example/trial/rules/branches/main*' => Http::response([
            ['type' => 'deletion'],
        ], 200),
        'https://api.github.com/repos/example/trial/rules/branches/broken*' => Http::response([], 500),
        'https://api.github.com/graphql' => Http::response([
            'data' => [
                'repository' => [
                    'pullRequest' => [
                        'mergeQueueEntry' => [
                            'id' => 'MQE_99',
                            'state' => 'QUEUED',
                            'position' => 2,
                            'headCommit' => ['oid' => MQ_HEAD],
                        ],
                    ],
                ],
            ],
        ], 200),
    ]);

    $api = app(HttpGitHubApi::class);

    expect($api->branchMergeQueueMethod('tok', $repo, 'release/2026'))->toBe('SQUASH')
        ->and($api->branchMergeQueueMethod('tok', $repo, 'main'))->toBeNull();

    expect(fn () => $api->branchMergeQueueMethod('tok', $repo, 'broken'))->toThrow(GitHubApiException::class);

    $entry = $api->pullRequestMergeQueueEntry('tok', $repo, 42);
    expect($entry)->toBeInstanceOf(GitHubMergeQueueEntry::class)
        ->and($entry?->entryId)->toBe('MQE_99')
        ->and($entry?->state)->toBe('QUEUED')
        ->and($entry?->position)->toBe(2)
        ->and($entry?->headCommitOid)->toBe(MQ_HEAD);
});

it('(1) keeps an entry pending when PR head OID matches admitted head even if merge-group headCommit differs', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 51);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/51#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    // GitHub's merge-group temporary commit SHA differs from the PR's head OID.
    $mergeGroupSha = str_repeat('d', 40);
    mqBindGitHub(function (MockInterface $github) use ($mergeGroupSha): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('AWAITING_CHECKS', $mergeGroupSha, 1, 'MQE_51'));
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);

    $operation->refresh();
    $record = TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole();
    expect($operation->status)->toBe(OperationStatus::Waiting)
        ->and($record->status)->toBe(TaskPullRequestMergeQueue::Pending)
        ->and($record->queue_entry_id)->toBe('MQE_51');
});

it('(2) reconciles a lost enqueue response after restart even when the Operation was marked failed, finishing exactly once', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 52);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/52#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    // Simulate lost response where Swamp/timeout marked the Operation Failed while the queue record stayed Pending.
    $operation->update(['status' => OperationStatus::Failed, 'error_code' => 'tasks_pr.merge_refused', 'finished_at' => now()]);
    app()->forgetInstance(StartTaskPullRequestStepAction::class);

    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(new GitHubPullRequest(
            state: GitHubPullRequestState::Merged,
            mergeable: null,
            mergeableState: null,
            headSha: MQ_HEAD,
            baseRef: 'release/2026',
            mergeCommitSha: MQ_MERGE_SHA,
        ));
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);

    $operation->refresh();
    $finishedAt = $operation->finished_at?->toIso8601String();
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->error_code)->toBeNull()
        ->and($operation->result['merged'])->toBeTrue()
        ->and($operation->result['merge_sha'])->toBe(MQ_MERGE_SHA)
        ->and(TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole()->status)->toBe(TaskPullRequestMergeQueue::Merged);

    // Second poll is a no-op (exactly once).
    mqBindGitHub(fn (MockInterface $github) => $github->shouldNotReceive('pullRequest', 'pullRequestMergeQueueEntry'));
    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0)
        ->and($operation->refresh()->finished_at?->toIso8601String())->toBe($finishedAt);
});

it('(3) defers removal before enqueue is confirmed and re-reads GitHub to catch merge-between-reads', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 53);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/53#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    expect($operation->status)->toBe(OperationStatus::Queued);

    // Pre-dispatch poll: PR is open and not yet queued -> must stay Pending, NOT Removed.
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });
    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);
    expect($operation->refresh()->status)->toBe(OperationStatus::Queued)
        ->and(TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole()->status)->toBe(TaskPullRequestMergeQueue::Pending);

    // Confirm enqueue (Waiting + queue_entry_id), then simulate merge-between-reads:
    // First pullRequest read returns Open, queue entry returns null, fresh pullRequest read returns Merged.
    $operation->update(['status' => OperationStatus::Waiting]);
    TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->update(['queue_entry_id' => 'MQE_53']);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->twice()->andReturn(
            mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD),
            new GitHubPullRequest(GitHubPullRequestState::Merged, null, null, MQ_HEAD, 'release/2026', mergeCommitSha: MQ_MERGE_SHA),
        );
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result['merge_sha'])->toBe(MQ_MERGE_SHA)
        ->and(TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole()->status)->toBe(TaskPullRequestMergeQueue::Merged);
});

it('(4) re-reads GitHub on original idempotency key replay even after a lost enqueue response marked the Operation failed', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 54);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/54#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $idempotency = app(OperationIdempotency::class);
    $first = $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-54', 'fp-54', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid()));
    $first->update(['status' => OperationStatus::Failed, 'error_code' => 'tasks_pr.merge_refused', 'finished_at' => now()]);

    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', str_repeat('e', 40), 1, 'MQE_54'));
    });

    $replayed = $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-54', 'fp-54', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_HEAD, 'test', (string) Str::uuid()));

    expect($replayed->id)->toBe($first->id)
        ->and($replayed->status)->toBe(OperationStatus::Waiting)
        ->and($replayed->result['queue_entry_id'])->toBe('MQE_54');
});

it('(5) adopts a preexisting merge-queue entry for the approved head with no local record and no duplicate write', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 55);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/55#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', str_repeat('f', 40), 1, 'MQE_PREEXISTING'));
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());

    // Adopted directly into Waiting without dispatching a Swamp enqueue run (dispatched_at is null, status is Waiting).
    expect($operation->status)->toBe(OperationStatus::Waiting)
        ->and($operation->dispatched_at)->toBeNull()
        ->and($operation->result['queued'])->toBeTrue()
        ->and($operation->result['queue_entry_id'])->toBe('MQE_PREEXISTING')
        ->and($operation->result['adopted'])->toBeTrue();

    $record = TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole();
    expect($record->status)->toBe(TaskPullRequestMergeQueue::Pending)
        ->and($record->queue_entry_id)->toBe('MQE_PREEXISTING');
});

it('(6) reads all effective base-branch rule pages and refuses partial or malformed HTTP 200 results', function (): void {
    $repo = GitHubRepository::fromOrigin('https://github.com/example/trial.git');
    assert($repo instanceof GitHubRepository);

    Http::fake([
        'https://api.github.com/repos/example/trial/rules/branches/paged*' => Http::sequence()
            ->push([['type' => 'deletion']], 200, ['Link' => '<https://api.github.com/repos/example/trial/rules/branches/paged?per_page=100&page=2>; rel="next"'])
            ->push([['type' => 'merge_queue', 'parameters' => ['merge_method' => 'SQUASH']]], 200),
        'https://api.github.com/repos/example/trial/rules/branches/partial*' => Http::sequence()
            ->push([['type' => 'deletion']], 200, ['Link' => '<https://api.github.com/repos/example/trial/rules/branches/partial?per_page=100&page=2>; rel="next"'])
            ->push([], 502),
        'https://api.github.com/repos/example/trial/rules/branches/malformed*' => Http::response(['message' => 'not-a-list'], 200),
    ]);

    $api = app(HttpGitHubApi::class);

    expect($api->branchMergeQueueMethod('tok', $repo, 'paged'))->toBe('SQUASH')
        ->and(fn () => $api->branchMergeQueueMethod('tok', $repo, 'partial'))->toThrow(GitHubApiException::class)
        ->and(fn () => $api->branchMergeQueueMethod('tok', $repo, 'malformed'))->toThrow(GitHubApiException::class);
});

it('(7) scopes merge result and idempotency to the admitted head so head B never receives head A success', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 57);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/57#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $idempotency = app(OperationIdempotency::class);
    $first = $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-57', 'fp-57', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid()));

    // GitHub confirms head A merged, then caller asks for head B (both fresh key and original idempotency key).
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(new GitHubPullRequest(
            state: GitHubPullRequestState::Merged,
            mergeable: null,
            mergeableState: null,
            headSha: MQ_HEAD,
            baseRef: 'release/2026',
            mergeCommitSha: MQ_MERGE_SHA,
        ));
    });

    expect(mqCode(fn () => app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_MOVED_HEAD, 'test', (string) Str::uuid())))->toBe('tasks_pr.head_moved')
        ->and(mqCode(fn () => $idempotency->under(OperationKinds::TasksPrMerge, 'idem-key-57', 'fp-57', fn (): Operation => app(StartTaskPullRequestStepAction::class)->merge($group->refresh(), MQ_MOVED_HEAD, 'test', (string) Str::uuid()))))->toBe('tasks_pr.head_moved')
        ->and($first->refresh()->status)->toBe(OperationStatus::Succeeded);
});

it('(blocker 1) preserves waiting when Swamp settlement replays an old failed enqueue run after GitHub confirmed queued', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 61);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/61#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    $operation->update(['status' => OperationStatus::Failed, 'error_code' => 'tasks_pr.merge_refused', 'finished_at' => now(), 'state' => ['swamp_run_id' => 'run-lost-61']]);

    // GitHub confirms queued -> poll moves Operation to Waiting.
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', str_repeat('e', 40), 1, 'MQE_61'));
    });
    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Waiting);

    // Swamp settlement replays the old failed run -> must preserve Waiting, not flip back to Failed.
    $projected = app(TaskPullRequestMergeProjection::class)->apply($operation->refresh(), [
        'run_id' => 'run-lost-61',
        'status' => OperationStatus::Failed->value,
        'started_at' => '2026-12-02T23:00:00Z',
        'finished_at' => '2026-12-02T23:00:05Z',
        'error_code' => 'tasks_pr.merge_refused',
        'result' => [],
        'failure' => ['failed_step' => 'Enqueue on expected head'],
    ]);

    expect($projected->status)->toBe(OperationStatus::Waiting)
        ->and($projected->error_code)->toBeNull()
        ->and(TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole()->status)->toBe(TaskPullRequestMergeQueue::Pending);
});

it('(blocker 2) rejects incomplete HTTP 200 PR payloads as unavailable so polling stays pending', function (array $payload): void {
    $repo = GitHubRepository::fromOrigin('https://github.com/example/trial.git');
    assert($repo instanceof GitHubRepository);

    Http::fake([
        'https://api.github.com/repos/example/trial/pulls/62' => Http::response($payload, 200),
    ]);

    expect(fn () => app(HttpGitHubApi::class)->pullRequest('tok', $repo, 62))
        ->toThrow(GitHubApiException::class);
})->with([
    'missing head' => [['state' => 'open', 'merged' => false]],
    'head alone without state or merged' => [['head' => ['sha' => MQ_HEAD]]],
    'closed without boolean merged flag' => [['state' => 'closed', 'head' => ['sha' => MQ_HEAD]]],
]);

it('(blocker 3) reconciles pending merge queue on public HTTP POST /api/v1/tasks/{task}/pr-merge same-key replay', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 63);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway-http-63', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.63', 'wireguard_ip' => '10.44.0.63', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);

    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/63#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $first = $this->withHeader('Idempotency-Key', 'http-idem-63')
        ->postJson("/api/v1/tasks/{$group->id}/pr-merge", ['head_sha' => MQ_HEAD]);
    $first->assertStatus(202);
    $opId = $first->json('data.id');

    // Simulate lost response leaving Operation failed while queue record stays pending, then GitHub confirms merge.
    Operation::query()->whereKey($opId)->update(['status' => OperationStatus::Failed, 'error_code' => 'tasks_pr.merge_refused', 'finished_at' => now()]);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(new GitHubPullRequest(
            state: GitHubPullRequestState::Merged,
            mergeable: null,
            mergeableState: null,
            headSha: MQ_HEAD,
            baseRef: 'release/2026',
            mergeCommitSha: MQ_MERGE_SHA,
        ));
    });

    $second = $this->withHeader('Idempotency-Key', 'http-idem-63')
        ->postJson("/api/v1/tasks/{$group->id}/pr-merge", ['head_sha' => MQ_HEAD]);
    $second->assertStatus(202)
        ->assertJsonPath('data.id', $opId)
        ->assertJsonPath('data.status', OperationStatus::Succeeded->value)
        ->assertJsonPath('data.result.merged', true)
        ->assertJsonPath('data.result.merge_sha', MQ_MERGE_SHA);
});

it('(blocker 4) refuses direct squash on empty object, numeric-key object, empty rule type, or malformed Link header', function (string $body, array $headers): void {
    $repo = GitHubRepository::fromOrigin('https://github.com/example/trial.git');
    assert($repo instanceof GitHubRepository);

    Http::fake([
        'https://api.github.com/repos/example/trial/rules/branches/bad*' => Http::response($body, 200, array_merge(['Content-Type' => 'application/json'], $headers)),
    ]);

    expect(fn () => app(HttpGitHubApi::class)->branchMergeQueueMethod('tok', $repo, 'bad'))
        ->toThrow(GitHubApiException::class);
})->with([
    'empty JSON object' => ['{}', []],
    'numeric-key JSON object' => ['{"0":{"type":"deletion"}}', []],
    'empty rule type' => ['[{"type":""}]', []],
    'malformed truncated Link header' => ['[{"type":"deletion"}]', ['Link' => '<https://api.github.com/repos/example/trial/rules/branches/bad?page=2']],
]);

it('(blocker 5) keeps a pre-dispatch cancelled Operation cancelled across GitHub polls', function (GitHubPullRequest $pull, ?GitHubMergeQueueEntry $entry): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 65);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/65#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    expect($operation->attempts)->toBe(0);

    app(CancelOperationAction::class)->execute($operation);
    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled);

    mqBindGitHub(function (MockInterface $github) use ($pull, $entry): void {
        $github->shouldReceive('pullRequest')->andReturn($pull);
        $github->shouldReceive('pullRequestMergeQueueEntry')->andReturn($entry);
    });

    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Cancelled);
})->with([
    'open unqueued PR' => [mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD), null],
    'externally queued PR' => [mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD), new GitHubMergeQueueEntry('QUEUED', str_repeat('e', 40), 1, 'MQE_65')],
    'externally merged PR' => [new GitHubPullRequest(GitHubPullRequestState::Merged, null, null, MQ_HEAD, 'release/2026', mergeCommitSha: MQ_MERGE_SHA), null],
]);

it('(blocker 6) keeps an adopted merge-queue entry waiting across the 31-minute Swamp timeout budget', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 66);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/66#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', str_repeat('f', 40), 1, 'MQE_66'));
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    expect($operation->status)->toBe(OperationStatus::Waiting);

    $this->travel(31)->minutes();
    app(ReconcileSwampOperations::class)->handle(app(SwampCommandStep::class), app(ExpireOperationAction::class));

    expect($operation->refresh()->status)->toBe(OperationStatus::Waiting)
        ->and($operation->error_code)->toBeNull();
});

it('(round 3a) preserves waiting across 31-minute Swamp timeout when a bound swamp_run_id has unreadable history', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 67);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/67#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    $operation->update(['state' => ['swamp_run_id' => 'run-bound-67'], 'status' => OperationStatus::Running]);

    // GitHub confirms queued -> poll moves Operation to Waiting.
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('QUEUED', str_repeat('e', 40), 1, 'MQE_67'));
    });
    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Waiting);

    // Advance 31 minutes and make Swamp history unreadable -> ReconcileSwampOperations must preserve Waiting.
    $this->travel(31)->minutes();
    Http::fake(['*' => Http::response([], 502)]);
    app(ReconcileSwampOperations::class)->handle(app(SwampCommandStep::class), app(ExpireOperationAction::class));

    expect($operation->refresh()->status)->toBe(OperationStatus::Waiting)
        ->and($operation->error_code)->toBeNull()
        ->and(TaskPullRequestMergeQueue::query()->where('operation_id', $operation->id)->sole()->status)->toBe(TaskPullRequestMergeQueue::Pending);
});

it('(round 3b) preserves GitHub-confirmed AWAITING_CHECKS when Swamp settlement replays an older QUEUED enqueue receipt', function (): void {
    $group = mqExternalGroup(defaultBranch: 'main', prNumber: 68);
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: MQ_HEAD, appSlug: 'github-actions'),
        ]);
        $github->shouldReceive('reviews')->andReturn([
            new GitHubReview(1, 2, 'reviewer-bot', GitHubReviewState::Approved, MQ_HEAD, new DateTimeImmutable('2026-12-01T00:00:00Z'), 'https://github.com/example/trial/pull/68#review-1', ''),
        ]);
        $github->shouldReceive('branchMergeQueueMethod')->once()->andReturn('SQUASH');
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(null);
    });

    $operation = app(StartTaskPullRequestStepAction::class)->merge($group, MQ_HEAD, 'test', (string) Str::uuid());
    $operation->update(['state' => ['swamp_run_id' => 'run-bound-68'], 'status' => OperationStatus::Running]);

    // GitHub poll updates queue_state to AWAITING_CHECKS.
    mqBindGitHub(function (MockInterface $github): void {
        $github->shouldReceive('pullRequest')->once()->andReturn(mqApprovedOpenPr(baseRef: 'release/2026', head: MQ_HEAD));
        $github->shouldReceive('pullRequestMergeQueueEntry')->once()->andReturn(new GitHubMergeQueueEntry('AWAITING_CHECKS', str_repeat('e', 40), 1, 'MQE_68'));
    });
    expect(Artisan::call('task:pr-merge-queue-poll'))->toBe(0)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Waiting)
        ->and($operation->result['queue_state'])->toBe('AWAITING_CHECKS');

    // Replaying the older Swamp QUEUED receipt must preserve Waiting and AWAITING_CHECKS.
    $projected = app(TaskPullRequestMergeProjection::class)->apply($operation->refresh(), [
        'run_id' => 'run-bound-68',
        'status' => OperationStatus::Succeeded->value,
        'started_at' => '2026-12-02T23:00:00Z',
        'finished_at' => '2026-12-02T23:00:05Z',
        'result' => [
            'pr_receipt' => json_encode([
                'queued' => true,
                'head_sha' => MQ_HEAD,
                'queue_entry_id' => 'MQE_68',
                'queue_state' => 'QUEUED',
            ], JSON_THROW_ON_ERROR),
        ],
    ]);

    expect($projected->status)->toBe(OperationStatus::Waiting)
        ->and($projected->result['queue_state'])->toBe('AWAITING_CHECKS');
});
