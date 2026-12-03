<?php

declare(strict_types=1);

use App\Actions\Tasks\StartTaskPublishAction;
use App\Actions\Tasks\UpdateTaskAction;
use App\Data\Tasks\StartTaskPublishData;
use App\Data\Tasks\UpdateTaskData;
use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubReview;
use App\Domain\GitHub\GitHubReviewState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskApprovalCarry;
use App\Domain\Tasks\TaskCheckStatus;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupDone;
use App\Domain\Tasks\TaskHandoffs;
use App\Domain\Tasks\TaskHandoffType;
use App\Domain\Tasks\TaskPullRequestEvidence;
use App\Domain\Tasks\TaskStatus;
use App\Domain\Tasks\TaskType;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Activity;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskCheck;
use App\Models\TaskHandoff;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Mockery\MockInterface;
use Tests\Support\SwampNodeFixture;
use Tests\Support\TaskDoneFixture;

uses(LazilyRefreshDatabase::class);

const CarryCommit = 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee';
const CarryMerge = '9999999999999999999999999999999999999999';
const CarryMain = 'ffffffffffffffffffffffffffffffffffffffff';
const CarryPatch = '1234567890123456789012345678901234567890';

beforeEach(function (): void {
    SwampNodeFixture::ensure();
    Queue::fake([StartAdmittedSwampRun::class]);
    app(TaskExtensionState::class)->enable();
});

/**
 * What a check's commit records (docs/reference/tasks.md#a-carried-approval): by default the empty wrapper of Git's clean merge of the
 * approved commit with a main commit, with the approved check's task diff.
 *
 * @param  array<string, mixed>  $overrides
 * @return array<string, mixed>
 */
function carryFacts(array $overrides = []): array
{
    return [...['wrapped' => CarryMerge, 'parents' => [TaskDoneFixture::Commit, CarryMain], 'default_commit' => CarryMain, 'default_parents' => [CarryMain],
        'git_merge' => true, 'tree_changed' => false, 'merge_base' => CarryMain, 'patch_id' => CarryPatch], ...$overrides];
}

/**
 * A done task copy whose check C0 the reviewer approved with an approve receipt and recorded its facts, and a newer passed handoff check C1 of its subtask with FACTS.
 *
 * @param  array<string, mixed>|null  $facts
 * @return array{TaskDoneFixture, TaskCheck}
 */
function carryWorld(?array $facts = []): array
{
    $world = TaskDoneFixture::make();
    $world->check->update(['merge_facts' => ['wrapped' => TaskDoneFixture::Commit, 'parents' => [str_repeat('a', 40)], 'default_commit' => str_repeat('a', 40),
        'default_parents' => [str_repeat('a', 40)], 'git_merge' => false, 'tree_changed' => false, 'merge_base' => str_repeat('a', 40), 'patch_id' => CarryPatch],
        // The reviewer's accepted approval of C0: the review receipt its turn posted.
        'review_receipt' => ['verdict' => 'approve', 'findings' => []], 'review_receipt_operation_id' => $world->turn->id]);
    // The reviewer turn reviewed C0: its `check` input names the check that holds its receipt.
    $world->turn->update(['input' => [...$world->turn->input, 'check' => $world->check->id]]);
    $c1 = TaskDoneFixture::check($world->group, $world->subtask, CarryCommit);
    $c1->update(['merge_facts' => $facts === null ? null : carryFacts($facts)]);

    return [$world, $c1->refresh()];
}

it('carries the approval of C0 to a clean merge with main that keeps the task diff, records it once, and publish takes C1 as the done check', function (): void {
    [$world, $c1] = carryWorld();

    expect(TaskApprovalCarry::source($world->group, $c1)?->id)->toBe($world->check->id)
        ->and(TaskApprovalCarry::source($world->group, $c1->refresh())?->id)->toBe($world->check->id);

    $c1->refresh();
    $activity = Activity::query()->where('description', TaskApprovalCarry::Activity)->sole();
    expect($c1->approval_carried_from_check_id)->toBe($world->check->id)
        ->and($c1->pr_title)->toBe(TaskDoneFixture::Title)
        ->and($c1->pr_text_operation_id)->toBe($world->turn->id)
        ->and($activity->subject_id)->toBe($world->group->id)
        ->and($activity->properties?->only(['check_id', 'commit', 'source_check_id', 'source_commit', 'merge', 'parents', 'default_commit', 'patch_id', 'source_patch_id'])->all())->toBe([
            'check_id' => $c1->id, 'commit' => CarryCommit, 'source_check_id' => $world->check->id, 'source_commit' => TaskDoneFixture::Commit, 'merge' => CarryMerge,
            'parents' => [TaskDoneFixture::Commit, CarryMain], 'default_commit' => CarryMain, 'patch_id' => CarryPatch, 'source_patch_id' => CarryPatch,
        ])
        ->and(app(TaskGroupDone::class)->check($world->group->refresh())?->id)->toBe($c1->id);

    $publish = app(StartTaskPublishAction::class)->execute($world->group->refresh(), new StartTaskPublishData, 'person', null);
    expect($publish->input['check'])->toBe($c1->id)
        ->and(data_get($publish->input, 'pull_request.title'))->toBe(TaskDoneFixture::Title);
});

it('needs a reviewer turn for a merge that Git did not make alone, a changed task diff, an extra commit or a wrapper that changes the tree', function (array $facts): void {
    [$world, $c1] = carryWorld($facts);

    expect(TaskApprovalCarry::source($world->group, $c1))->toBeNull()
        ->and($c1->refresh()->approval_carried_from_check_id)->toBeNull()
        ->and(Activity::query()->where('description', TaskApprovalCarry::Activity)->exists())->toBeFalse()
        ->and(app(TaskGroupDone::class)->check($world->group->refresh()))->toBeNull();
})->with([
    'a conflict-resolved merge' => [['git_merge' => false]],
    'a task diff that main changed without a conflict' => [['patch_id' => str_repeat('7', 40)]],
    'an extra commit on the merge' => [['parents' => [CarryMerge], 'default_parents' => [], 'git_merge' => false]],
    'a merge of an extra commit with main' => [['parents' => [str_repeat('8', 40), CarryMain]]],
    'a merge with a commit that is not on main' => [['default_parents' => []]],
    'a wrapper that changes the tree' => [['tree_changed' => true]],
    'no task diff' => [['patch_id' => null]],
]);

it('carries nothing to or from a check that recorded no facts', function (bool $source): void {
    [$world, $c1] = carryWorld($source ? [] : null);
    if ($source) {
        $world->check->update(['merge_facts' => null]);
    }

    expect(TaskApprovalCarry::source($world->group, $c1))->toBeNull();
})->with(['the approved check' => [true], 'the new check' => [false]]);

it('never carries across a rejected review, to a failed check, or in a group that requires a final review', function (Closure $change): void {
    [$world, $c1] = carryWorld();
    $change($world, $c1);

    expect(TaskApprovalCarry::source($world->group->refresh(), $c1->refresh()))->toBeNull();
})->with([
    'a rejected C0' => [fn (TaskDoneFixture $world) => $world->check->update(['review_receipt' => ['verdict' => 'changes', 'findings' => ['correctness']]])],
    'a rejected C1' => [fn (TaskDoneFixture $world, TaskCheck $c1) => $c1->update(['review_receipt' => ['verdict' => 'changes', 'findings' => ['correctness']],
        'review_receipt_operation_id' => TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, CarryCommit, now())->id])],
    'a newer no_receipt review row of a gated group' => [function (TaskDoneFixture $world): void {
        $world->group->update(['handoffs_gated' => true]);
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $world->turn->id, 'type' => TaskHandoffType::Review,
            'receipt' => ['verdict' => 'approve', 'findings' => []], 'rejected' => false, 'rejection_reason' => '']);
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, CarryCommit, now())->id,
            'type' => TaskHandoffType::Review, 'receipt' => null, 'rejected' => true, 'rejection_reason' => TaskHandoffs::NoReceipt]);
    }],
    'a failed C1' => [fn (TaskDoneFixture $world, TaskCheck $c1) => $c1->update(['status' => TaskCheckStatus::Failed])],
    'a final review' => [fn (TaskDoneFixture $world) => Task::query()->create(['parent_id' => $world->group->id, 'position' => 2, 'title' => 'Final review', 'brief' => 'Review it.',
        'status' => TaskStatus::Completed, 'type' => TaskType::FinalReview])],
]);

it('carries along a chain of clean merges', function (): void {
    [$world, $c1] = carryWorld();
    $c2 = TaskDoneFixture::check($world->group, $world->subtask, str_repeat('6', 40));
    $c2->update(['merge_facts' => carryFacts(['parents' => [CarryCommit, str_repeat('5', 40)], 'default_parents' => [str_repeat('5', 40)]])]);

    // C1's commit has no review of its own: the chain goes on through C1's own clean merge to C0, with no carry recorded on C1 first.
    expect(TaskApprovalCarry::source($world->group, $c2->refresh())?->id)->toBe($c1->id)
        ->and(array_map(static fn (TaskCheck $check): int => $check->id, TaskApprovalCarry::chain($world->group, $c2->refresh())))->toBe([$c2->id, $c1->id, $world->check->id]);
});

it('takes only an accepted approve receipt as the approval: pull request text alone and a no_receipt review never carry, and an approve without text does', function (Closure $change, bool $carries): void {
    [$world, $c1] = carryWorld();
    $change($world);

    expect(TaskApprovalCarry::source($world->group->refresh(), $c1)?->id)->toBe($carries ? $world->check->id : null);
})->with([
    'pull request text with no receipt' => [fn (TaskDoneFixture $world) => $world->check->update(['review_receipt' => null, 'review_receipt_operation_id' => null]), false],
    'a no_receipt review row of a gated group' => [function (TaskDoneFixture $world): void {
        $world->group->update(['handoffs_gated' => true]);
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $world->turn->id, 'type' => TaskHandoffType::Review, 'receipt' => null,
            'rejected' => true, 'rejection_reason' => TaskHandoffs::NoReceipt]);
    }, false],
    'an accepted approve review row of a gated group' => [function (TaskDoneFixture $world): void {
        $world->group->update(['handoffs_gated' => true]);
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $world->turn->id, 'type' => TaskHandoffType::Review,
            'receipt' => ['verdict' => 'approve', 'findings' => []], 'rejected' => false, 'rejection_reason' => '']);
    }, true],
    'an approve receipt with no pull request text' => [fn (TaskDoneFixture $world) => $world->check->update(['pr_title' => null, 'pr_body' => null, 'pr_text_operation_id' => null]), true],
]);

it('keeps publication\'s need for pull request text when the carried approval sent none', function (): void {
    [$world, $c1] = carryWorld();
    $world->check->update(['pr_title' => null, 'pr_body' => null, 'pr_text_operation_id' => null]);

    expect(TaskApprovalCarry::source($world->group, $c1)?->id)->toBe($world->check->id)
        ->and($c1->refresh()->pr_title)->toBeNull()
        ->and(fn () => app(StartTaskPublishAction::class)->execute($world->group->refresh(), new StartTaskPublishData, 'person', null))
        ->toThrow(ResourceOperationException::class);
});

it('finds the approval by its reviewer turn, so a repeat check of the approved commit never hides it, and a later rejection of that commit still wins', function (bool $rejected): void {
    [$world, $c1] = carryWorld();
    // A repeat check of the approved commit, newer than C0, that no reviewer turn reviewed: it must not hide C0's approval.
    $repeat = TaskDoneFixture::check($world->group, $world->subtask, TaskDoneFixture::Commit);
    $repeat->update(['merge_facts' => $world->check->merge_facts]);
    $c1->update(['created_at' => now()]);
    $c2 = TaskDoneFixture::check($world->group, $world->subtask, str_repeat('6', 40));
    $c2->update(['merge_facts' => carryFacts()]);
    if ($rejected) {
        $repeat->update(['review_receipt' => ['verdict' => 'changes', 'findings' => ['correctness']],
            'review_receipt_operation_id' => TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, TaskDoneFixture::Commit, now())->id]);
    }

    expect(TaskApprovalCarry::source($world->group, $c2->refresh())?->id)->toBe($rejected ? null : $world->check->id);
})->with(['an approved commit' => [false], 'a rejection after the approval' => [true]]);

it('accepts a carried approval at completion and publish of a gated group only while the delivery gate holds', function (bool $accepted): void {
    [$world, $c1] = carryWorld();
    $world->group->update(['handoffs_gated' => true]);
    TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $world->turn->id, 'type' => TaskHandoffType::Review,
        'receipt' => ['verdict' => 'approve', 'findings' => []], 'rejected' => false, 'rejection_reason' => '']);
    // The merge's delivery comes after the review: without the carry, the review of the older delivery does not count.
    TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => Operation::query()->where('input->check_id', $c1->id)->value('id'), 'type' => TaskHandoffType::Delivery, 'task_check_id' => $c1->id,
        'receipt' => null, 'rejected' => ! $accepted, 'rejection_reason' => $accepted ? '' : TaskHandoffs::FailedPart]);
    $world->subtask->update(['status' => TaskStatus::Running]);

    $complete = fn () => app(UpdateTaskAction::class)->execute($world->group->refresh(), $world->subtask->refresh(), new UpdateTaskData(null, null, null, status: TaskStatus::Completed));
    if (! $accepted) {
        expect($complete)->toThrow(ResourceOperationException::class, 'requires an accepted approving review');

        return;
    }
    expect($complete()->status)->toBe(TaskStatus::Completed);
    $publish = app(StartTaskPublishAction::class)->execute($world->group->refresh(), new StartTaskPublishData, 'person', null);
    expect($publish->input['check'])->toBe($c1->id);
})->with(['an accepted delivery' => [true], 'a rejected delivery' => [false]]);

it('reports a task with no subtask approved when a valid carry is recorded on its newest check, in the task and the list', function (): void {
    [$world, $c1] = carryWorld();
    $world->subtask->update(['type' => TaskType::Work]);
    TaskApprovalCarry::source($world->group, $c1);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit']));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);

    $this->getJson("/api/v1/tasks/{$world->group->id}")->assertOk()->assertJsonPath('data.work_review', 'approved');
    $this->getJson('/api/v1/tasks')->assertOk()->assertJsonPath('data.0.work_review', 'approved');

    // A carry that no longer holds is no approval.
    $world->check->update(['review_receipt' => ['verdict' => 'changes', 'findings' => ['correctness']]]);
    $this->getJson("/api/v1/tasks/{$world->group->id}")->assertOk()->assertJsonPath('data.work_review', 'not_approved');
});

/** The world's group as a group with a pull request that Orbit may merge, and a GitHub whose reviewer's newest review approved APPROVED. */
function carryMergeWorld(string $approved): TaskDoneFixture
{
    [$world, $c1] = carryWorld();
    $world->group->project->update(['merge_check' => 'Required checks', 'source_access' => 'github_app']);
    // Only a group that is no task copy reaches the approval: a copy's pull request is never Orbit's to merge (TaskPullRequest::refuseGroup).
    $world->group->update(['taskable_type' => null, 'taskable_id' => null, 'pr_url' => 'https://github.com/example/trial/pull/7',
        'watched_pr_url' => 'https://github.com/example/trial/pull/7', 'watched_pr_number' => 7, 'watched_pr_state' => 'open']);
    $world->instance->update(['task_workspace_owner_id' => null]);
    config(['task_pull_requests.reviewer' => 'nick']);
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization', 'https://github.com/apps/gate', 'unused'));
    app()->instance(GitHubApi::class, Mockery::mock(GitHubApi::class, function (MockInterface $github) use ($approved): void {
        $github->shouldReceive('repositoryInstallation')->andReturn(7);
        $github->shouldReceive('repositoryReviewsToken')->andReturn('reviews-token');
        $github->shouldReceive('repositoryChecksToken')->andReturn('checks-token');
        $github->shouldReceive('repositoryMetadataToken')->andReturn('metadata-token');
        $github->shouldReceive('branchMergeQueueMethod')->andReturn(null);
        $github->shouldReceive('pullRequest')->andReturn(new GitHubPullRequest(GitHubPullRequestState::Open, true, 'clean', CarryCommit, 'main', draft: false, authorLogin: 'someone', fromFork: false));
        $github->shouldReceive('checkRuns')->andReturn([new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: CarryCommit, appSlug: 'github-actions')]);
        $github->shouldReceive('reviews')->andReturn([new GitHubReview(1, 2, 'nick', GitHubReviewState::Approved, $approved, new DateTimeImmutable('2026-11-29T10:00:00Z'), 'https://github.com/example/trial/pull/7#review-1', '')]);
    }));

    return $world;
}

function carryMergeCode(TaskDoneFixture $world): ?string
{
    try {
        app(TaskPullRequestEvidence::class)->merge($world->group->refresh(), CarryCommit);

        return null;
    } catch (ResourceOperationException $exception) {
        return $exception->errorCode;
    }
}

it('accepts the reviewer\'s approval of C0 as the merge evidence of the head that it carries to', function (): void {
    expect(carryMergeCode(carryMergeWorld(TaskDoneFixture::Commit)))->toBeNull();
});

it('accepts the approval of C0 as the merge evidence of C2 along the chain C0, C1, C2', function (): void {
    $world = carryMergeWorld(TaskDoneFixture::Commit);
    $c1 = TaskCheck::query()->where('commit_sha', CarryCommit)->sole();
    $c1->update(['commit_sha' => str_repeat('4', 40), 'merge_facts' => carryFacts()]);
    $c2 = TaskDoneFixture::check($world->group, $world->subtask, CarryCommit);
    $c2->update(['merge_facts' => carryFacts(['parents' => [str_repeat('4', 40), str_repeat('5', 40)], 'default_parents' => [str_repeat('5', 40)]])]);

    expect(carryMergeCode($world))->toBeNull()
        ->and($c2->refresh()->approval_carried_from_check_id)->toBe($c1->id);
});

it('refuses the approval of C0 for a head that it does not carry to, and an approval of another commit', function (Closure $change, string $approved): void {
    $world = carryMergeWorld($approved);
    $change($world);

    expect(carryMergeCode($world))->toBe('tasks_pr.approval_missing');
})->with([
    'a changed task diff' => [fn (TaskDoneFixture $world) => TaskCheck::query()->where('commit_sha', CarryCommit)->update(['merge_facts' => json_encode(carryFacts(['patch_id' => str_repeat('7', 40)]))]), TaskDoneFixture::Commit],
    'an approval of another commit' => [fn () => null, str_repeat('3', 40)],
]);

/**
 * A reviewer turn on CHECK that posted a receipt with VERDICT to it, the Gateway's accepted receipt, then ended with STATUS.
 */
function carryReview(TaskDoneFixture $world, TaskCheck $check, string $verdict, OperationStatus $status = OperationStatus::Succeeded): Operation
{
    $turn = TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, (string) $check->commit_sha, now(), $status === OperationStatus::Succeeded ? 'done' : 'failed');
    $turn->update(['status' => $status, 'input' => [...$turn->input, 'check' => $check->id]]);
    $check->update(['review_receipt' => ['verdict' => $verdict, 'findings' => $verdict === 'approve' ? [] : ['correctness']], 'review_receipt_operation_id' => $turn->id]);

    return $turn;
}

/** The release of the world's group: refused with no done check when no approval carries. */
function carryPublishCode(TaskDoneFixture $world): ?string
{
    try {
        app(StartTaskPublishAction::class)->execute($world->group->refresh(), new StartTaskPublishData, 'person', null);

        return null;
    } catch (ResourceOperationException $exception) {
        return $exception->errorCode;
    }
}

it('takes the merge facts and the patch-id only from the check that the approving turn reviewed, never from a repeat check of its commit', function (?string $approvedPatch): void {
    [$world, $c1] = carryWorld();
    // C0, the approved check, recorded no facts or another task diff; a newer repeat check of its commit holds the patch-id of C1.
    $world->check->update(['merge_facts' => $approvedPatch === null ? null : [...$world->check->merge_facts, 'patch_id' => $approvedPatch]]);
    $repeat = TaskDoneFixture::check($world->group, $world->subtask, TaskDoneFixture::Commit);
    $repeat->update(['merge_facts' => [...(array) $c1->merge_facts, 'parents' => [str_repeat('a', 40)], 'git_merge' => false]]);
    $c2 = TaskDoneFixture::check($world->group, $world->subtask, str_repeat('6', 40));
    $c2->update(['merge_facts' => carryFacts()]);

    expect(TaskApprovalCarry::source($world->group, $c2->refresh()))->toBeNull()
        ->and(TaskApprovalCarry::source($world->group, $c1->refresh()))->toBeNull()
        ->and(carryPublishCode($world))->toBe('tasks.not_done');
})->with(['a repeat with no facts' => [null], 'a repeat with a different patch-id' => [str_repeat('7', 40)]]);

it('carries no approval after any later receipt that is not approve: an intermediate review, and a failed turn on the target, a repeat of the source or an intermediate merge', function (string $on, OperationStatus $status): void {
    [$world, $c1] = carryWorld();
    // C0, C1, C2: C1 is an intermediate clean merge of C0, C2 a clean merge of C1.
    $c2 = TaskDoneFixture::check($world->group, $world->subtask, str_repeat('6', 40));
    $c2->update(['merge_facts' => carryFacts(['parents' => [CarryCommit, str_repeat('5', 40)], 'default_parents' => [str_repeat('5', 40)]])]);
    expect(TaskApprovalCarry::chain($world->group, $c2->refresh()))->toHaveCount(3);
    $reviewed = match ($on) {
        'target' => $c2,
        'intermediate' => $c1,
        'source repeat' => TaskDoneFixture::check($world->group, $world->subtask, TaskDoneFixture::Commit),
    };
    carryReview($world, $reviewed, 'changes', $status);

    expect(TaskApprovalCarry::source($world->group, $c2->refresh()))->toBeNull()
        ->and(TaskApprovalCarry::source($world->group, $c1->refresh()))->toBeNull()
        ->and(carryPublishCode($world))->toBe('tasks.not_done');
})->with([
    'an intermediate changes review' => ['intermediate', OperationStatus::Succeeded],
    'a changes receipt, then a failed turn, on the target' => ['target', OperationStatus::Failed],
    'a changes receipt, then a failed turn, on a repeat of the source' => ['source repeat', OperationStatus::Failed],
    'a changes receipt, then a failed turn, on an intermediate merge' => ['intermediate', OperationStatus::Failed],
]);

it('carries a newer approval that came after a rejection', function (): void {
    [$world, $c1] = carryWorld();
    carryReview($world, $world->check, 'changes');
    expect(TaskApprovalCarry::source($world->group, $c1))->toBeNull();

    $approval = carryReview($world, $world->check, 'approve');

    expect(TaskApprovalCarry::source($world->group, $c1->refresh())?->id)->toBe($world->check->id)
        ->and(Activity::query()->where('description', TaskApprovalCarry::Activity)->sole()->properties?->get('review_operation_id'))->toBe($approval->id);
});

it('carries along 20 successive clean merges', function (): void {
    [$world, $c1] = carryWorld();
    $previous = $c1;
    for ($n = 1; $n <= 20; $n++) {
        $main = sprintf('%040x', 0xA000 + $n);
        $next = TaskDoneFixture::check($world->group, $world->subtask, sprintf('%040x', 0xB000 + $n));
        $next->update(['merge_facts' => carryFacts(['parents' => [(string) $previous->commit_sha, $main], 'default_parents' => [$main]])]);
        $previous = $next->refresh();
    }

    expect(TaskApprovalCarry::chain($world->group, $previous))->toHaveCount(22)
        ->and(TaskApprovalCarry::source($world->group, $previous)?->commit_sha)->toBe(sprintf('%040x', 0xB000 + 19))
        ->and(app(TaskGroupDone::class)->check($world->group->refresh())?->id)->toBe($previous->id);
});

it('carries no approval of C0 to a sibling merge once a newer reviewer turn ran, even after a re-review overwrote the rejection', function (bool $gated, OperationStatus $rereview): void {
    [$world, $c1] = carryWorld();
    if ($gated) {
        $world->group->update(['handoffs_gated' => true]);
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $world->turn->id, 'type' => TaskHandoffType::Review,
            'receipt' => ['verdict' => 'approve', 'findings' => []], 'rejected' => false, 'rejection_reason' => '']);
    }
    // A reviewer rejects C1; in the gated group a turn then fails; a re-review posts approve on C1 and overwrites C1's receipt.
    $rejection = carryReview($world, $c1, 'changes');
    if ($gated) {
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $rejection->id, 'type' => TaskHandoffType::Review,
            'receipt' => ['verdict' => 'changes', 'findings' => ['correctness']], 'rejected' => false, 'rejection_reason' => '']);
        $failed = TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, CarryCommit, now(), 'failed');
        $failed->update(['status' => OperationStatus::Failed, 'input' => [...$failed->input, 'check' => $c1->id]]);
    }
    $approval = carryReview($world, $c1, 'approve', $rereview);
    if ($gated) {
        TaskHandoff::query()->create(['task_id' => $world->subtask->id, 'operation_id' => $approval->id, 'type' => TaskHandoffType::Review,
            'receipt' => ['verdict' => 'approve', 'findings' => []], 'rejected' => false, 'rejection_reason' => '']);
    }
    // A sibling clean merge of C0 with a newer main, with C0's task diff.
    $sibling = TaskDoneFixture::check($world->group, $world->subtask, str_repeat('6', 40));
    $sibling->update(['merge_facts' => carryFacts(['parents' => [TaskDoneFixture::Commit, str_repeat('5', 40)], 'default_parents' => [str_repeat('5', 40)]])]);

    expect(TaskApprovalCarry::source($world->group->refresh(), $sibling->refresh()))->toBeNull()
        ->and(Activity::query()->where('description', TaskApprovalCarry::Activity)->exists())->toBeFalse()
        ->and(carryPublishCode($world))->toBe('tasks.not_done');
})->with([
    'gated: a rejection, a failed turn, then a successful re-review' => [true, OperationStatus::Succeeded],
    'ungated: a rejection, then a succeeding re-review' => [false, OperationStatus::Succeeded],
    'ungated: a rejection, then a failing re-review' => [false, OperationStatus::Failed],
]);

it('lets only the newest reviewer turn approve: its approval carries through its own reviewed check, and a newer turn of any end disqualifies it', function (): void {
    [$world, $c1] = carryWorld();
    $failed = TaskDoneFixture::reviewerTurn($world->group, $world->subtask, $world->reviewer, str_repeat('9', 40), now(), 'failed');
    $failed->update(['status' => OperationStatus::Failed]);

    expect(TaskApprovalCarry::source($world->group, $c1))->toBeNull();

    $approval = carryReview($world, $world->check, 'approve');
    expect(TaskApprovalCarry::source($world->group, $c1->refresh())?->id)->toBe($world->check->id)
        ->and(Activity::query()->where('description', TaskApprovalCarry::Activity)->sole()->properties?->get('review_operation_id'))->toBe($approval->id);
});
