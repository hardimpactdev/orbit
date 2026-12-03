<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubMergeQueueEntry;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubReviewOverflowException;
use App\Domain\GitHub\RepositoryPullRequestAccess;
use App\Domain\GitHub\RequiredCheckState;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Project;
use App\Models\Task;

/** Read-only evidence for the ready and merge steps. The Gateway reads GitHub here and changes nothing on it. */
final readonly class TaskPullRequestEvidence
{
    public function __construct(private RepositoryPullRequestAccess $access, private GitHubApi $github) {}

    public static function reviewer(): string
    {
        $login = config('task_pull_requests.reviewer');

        return is_string($login) && $login !== '' ? $login : throw new ResourceOperationException('tasks_pr.reviewer_missing', 'The Gateway has no reviewer for task pull requests.', 409);
    }

    public function ready(Task $group, string $head, string $mode): TaskPullRequestTarget
    {
        $target = $this->target($group, $head);
        if ($mode === 'manual' && strcasecmp($target->pull->authorLogin ?? '', self::reviewer()) === 0) {
            throw new ResourceOperationException('tasks_pr.reviewer_is_author', 'GitHub refuses a review request from the author of the pull request.', 409);
        }

        return $target;
    }

    public function merge(Task $group, string $head): TaskPullRequestTarget
    {
        // Before any GitHub read: a task copy's pull request is never Orbit's to merge.
        TaskPullRequest::refuseGroup($group);
        $target = $this->target($group, $head);
        // A head on the task branch of a copy group on this repository, of any Project, is a copy's pull request too.
        TaskPullRequest::refuseBranch($group->project, $target->pull->headRef);
        if ($target->pull->draft) {
            throw new ResourceOperationException('tasks_pr.draft', 'The pull request is still a draft; take it out of draft first.', 409);
        }
        $this->requireApproval($group, $target, $head);
        [$mergeMode, $queueEntry] = $this->mergeMode($target);

        return new TaskPullRequestTarget($target->repository, $target->number, $target->pull, $target->checks, $mergeMode, $queueEntry);
    }

    /**
     * Reads effective rulesets for the pull request's actual base ref. A required SQUASH merge queue admits an enqueue
     * (or adopts an existing entry); a confirmed absence of a merge_queue rule admits direct squash; any read failure
     * or non-SQUASH queue stops the write.
     *
     * @return array{0: string, 1: GitHubMergeQueueEntry|null}
     */
    private function mergeMode(TaskPullRequestTarget $target): array
    {
        $baseRef = $target->pull->baseRef;
        if (! is_string($baseRef) || $baseRef === '') {
            throw new ResourceOperationException('tasks_pr.github_unreadable', 'The Gateway could not determine the pull request base branch.', 502);
        }
        try {
            $method = $this->github->branchMergeQueueMethod($this->access->metadataToken($target->repository), $target->repository, $baseRef);
            if ($method === null) {
                return ['squash', null];
            }
            if ($method !== 'SQUASH') {
                throw new ResourceOperationException('tasks_pr.merge_queue_unsupported', 'The base branch merge queue requires '.$method.', not SQUASH.', 409);
            }
            // Verify the merge queue state is readable before admitting an enqueue, and capture any preexisting entry.
            $entry = $this->github->pullRequestMergeQueueEntry($this->access->reviewsToken($target->repository), $target->repository, $target->number);
        } catch (GitHubApiException $exception) {
            throw $this->unreadable($exception);
        }

        return ['enqueue', $entry];
    }

    /** The reviewer approved the head, or the approved commit whose approval carries to the head's check (docs/reference/tasks.md#a-carried-approval). */
    private function requireApproval(Task $group, TaskPullRequestTarget $target, string $head): void
    {
        try {
            $reviews = $this->github->reviews($this->access->reviewsToken($target->repository), $target->repository, $target->number);
        } catch (GitHubApiException|GitHubReviewOverflowException $exception) {
            throw $this->unreadable($exception);
        }
        $gate = PullRequestGate::manual($reviews, $head, self::reviewer());
        // The reviewer's newest decision may approve any commit of the head's validated chain (TaskApprovalCarry::chain).
        foreach ($gate === PullRequestGateState::Approved ? [] : array_slice(TaskApprovalCarry::onHead($group, $head), 1) as $source) {
            if (is_string($source->commit_sha) && PullRequestGate::manual($reviews, $source->commit_sha, self::reviewer()) === PullRequestGateState::Approved) {
                $gate = PullRequestGateState::Approved;
                break;
            }
        }
        if ($gate !== PullRequestGateState::Approved) {
            throw new ResourceOperationException('tasks_pr.approval_missing', 'The reviewer has not approved this head.', 409, details: ['state' => $gate->value]);
        }
    }

    private function target(Task $group, string $head): TaskPullRequestTarget
    {
        $group->loadMissing('project');
        $project = $group->project;
        $repository = GitHubRepository::fromOrigin($project->repositoryUrl());
        $number = $group->watched_pr_number;
        $url = $group->watched_pr_url;
        if ($group->parent_id !== null || $group->orchestration !== TaskOrchestration::External || ! $repository instanceof GitHubRepository
            || ! is_int($number) || $number < 1 || ! is_string($url) || $repository->pullRequestNumber($url) !== $number) {
            throw new ResourceOperationException('tasks_pr.no_pull_request', 'The group needs a published pull request.', 409);
        }

        return $this->read($project, $repository, $number, $head);
    }

    /**
     * A pull request that no Task group watches: open, out of draft, into the default branch, from a branch of the repository itself, on the exact head,
     * with the merge check passed on it. The call to merge it is the approval,
     * so no review is read.
     */
    public function outside(Project $project, int $number, string $head): TaskPullRequestTarget
    {
        $repository = GitHubRepository::fromOrigin($project->repositoryUrl());
        if (! $repository instanceof GitHubRepository) {
            throw new ResourceOperationException('tasks_pr.no_pull_request', 'The Project needs a GitHub repository.', 409);
        }
        $target = $this->read($project, $repository, $number, $head);
        if ($target->pull->draft) {
            throw new ResourceOperationException('tasks_pr.draft', 'The pull request is still a draft.', 409);
        }
        if ($target->pull->baseRef !== $project->default_branch) {
            throw new ResourceOperationException('tasks_pr.wrong_base', 'The pull request does not target the default branch of the Project.', 409);
        }
        if ($target->pull->fromFork) {
            throw new ResourceOperationException('tasks_pr.from_fork', 'A pull request from a fork is not merged here: its own workflow can report the merge check.', 409);
        }

        return $target;
    }

    private function read(Project $project, GitHubRepository $repository, int $number, string $head): TaskPullRequestTarget
    {
        try {
            $pull = $this->github->pullRequest($this->access->reviewsToken($repository), $repository, $number);
            if ($pull->state !== GitHubPullRequestState::Open) {
                throw new ResourceOperationException('tasks_pr.no_pull_request', 'The pull request is not open.', 409);
            }
            if ($pull->headSha !== $head) {
                throw new ResourceOperationException('tasks_pr.head_moved', 'The pull request head is not the admitted head.', 409);
            }
            $name = $project->mergeCheckName();
            $token = $name === null ? null : $this->access->checksToken($repository);
            $runs = $token === null ? [] : $this->github->checkRuns($token, $repository, $head, $name);
            $state = $name === null ? 'not_configured' : ($token === null ? 'unreadable' : RequiredCheckState::of($runs, $head, $name)->value);
        } catch (GitHubApiException $exception) {
            throw $this->unreadable($exception);
        }
        if ($state !== RequiredCheckState::Passed->value) {
            throw new ResourceOperationException('tasks_pr.checks_not_passed', 'The Project merge check did not pass on this head.', 409, details: ['state' => $state]);
        }

        // Explicit public fields only: GitHub output summaries, URLs and credentials never enter a turn.
        $conclusions = array_values(array_map(static fn (GitHubCheckRun $run): array => [
            'name' => $run->name, 'conclusion' => $run->conclusion, 'status' => $run->status, 'head' => $run->headSha, 'app' => $run->appSlug,
        ], array_filter($runs, static fn (GitHubCheckRun $run): bool => $run->name === $name)));

        return new TaskPullRequestTarget($repository, $number, $pull, $conclusions);
    }

    private function unreadable(GitHubApiException|GitHubReviewOverflowException $exception): ResourceOperationException
    {
        report($exception);

        return new ResourceOperationException('tasks_pr.github_unreadable', 'The Gateway could not read the pull request from GitHub.', 502);
    }
}
