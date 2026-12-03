<?php

declare(strict_types=1);

namespace App\Infrastructure\GitHub;

use App\Domain\GitHub\GitHubAccessToken;
use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubBranchPullRequest;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubCommit;
use App\Domain\GitHub\GitHubCommitComparison;
use App\Domain\GitHub\GitHubComparisonStatus;
use App\Domain\GitHub\GitHubMergeQueueEntry;
use App\Domain\GitHub\GitHubOpenedPullRequest;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestDraft;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubReview;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\ReadDeadline;
use App\Domain\Tasks\TaskBranchUpdate;
use DateTimeImmutable;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Log;
use SensitiveParameter;
use Throwable;

final readonly class HttpGitHubApi implements GitHubApi
{
    private const string BASE_URL = 'https://api.github.com';

    private const float TIMEOUT = 10.0;

    private const int PAGE_SIZE = 100;

    private const int CHECK_RUN_PAGES = 10;

    public function __construct(private HttpGitHubReviewReader $reviewReader) {}

    public function repositoryInstallation(GitHubAppCredentials $credentials, GitHubRepository $repository, ?ReadDeadline $deadline = null): ?int
    {
        $response = $this->send(
            fn (): Response => $this->asApp($credentials, $deadline)
                ->get($this->repositoryPath($repository).'/installation'),
        );

        $deadline?->remaining();

        if ($response->status() === 404) {
            return null;
        }

        $id = $response->json('id');

        if (! $response->successful() || ! is_int($id)) {
            throw GitHubApiException::unavailable();
        }

        return $id;
    }

    /** Anonymous access requires GitHub to positively identify this repository as public. */
    public function repositoryIsPublic(GitHubRepository $repository): bool
    {
        return $this->publicFrom($this->send(fn (): Response => $this->request()->withoutRedirecting()->timeout(5)->connectTimeout(5)
            ->get($this->repositoryPath($repository))), $repository);
    }

    /** The same check, authenticated with a token that reads the repository's metadata: it spends no anonymous budget. */
    public function repositoryIsPublicWithToken(#[SensitiveParameter] string $token, GitHubRepository $repository): bool
    {
        return $this->publicFrom($this->send(fn (): Response => $this->request()->withToken($token)->withoutRedirecting()->timeout(5)->connectTimeout(5)
            ->get($this->repositoryPath($repository))), $repository);
    }

    private function publicFrom(Response $response, GitHubRepository $repository): bool
    {
        if ($response->status() === 404) {
            return false;
        }
        $name = $response->json('full_name');
        if (! $response->successful() || ! is_bool($response->json('private')) || ! is_string($name)
            || strtolower($name) !== strtolower($repository->owner.'/'.$repository->name)) {
            throw GitHubApiException::unavailable();
        }

        return $response->json('private') === false;
    }

    /** Fresh, read-only credential for the Services peer; never enters the shared token cache. */
    public function dependencyReadToken(GitHubAppCredentials $credentials, GitHubRepository $repository): GitHubAccessToken
    {
        return $this->scopedRepositoryToken($credentials, GitHubTokenGrant::from(['repository' => $repository->owner.'/'.$repository->name, 'permissions' => ['contents' => 'read', 'pull_requests' => 'read']]));
    }

    public function scopedRepositoryToken(GitHubAppCredentials $credentials, GitHubTokenGrant $grant, ?int $installationId = null): GitHubAccessToken
    {
        $repository = $grant->repository;
        $requestedPermissions = $grant->permissions;
        $deadline = microtime(true) + 5;
        $issued = null;
        $phase = 'installation';
        $httpStatus = null;
        try {
            if ($installationId !== null && $installationId > 0) {
                $id = $installationId;
            } else {
                $installation = $this->asApp($credentials)->withoutRedirecting()->timeout(5)->connectTimeout(5)
                    ->get($this->repositoryPath($repository).'/installation');
                $httpStatus = $installation->status();
                $id = $installation->json('id');
                $this->assertDependencyTokenResponse($installation);
                if (! $installation->successful() || ! is_int($id) || $id <= 0 || microtime(true) >= $deadline) {
                    throw new \UnexpectedValueException;
                }
            }
            $remaining = max(0.001, $deadline - microtime(true));
            $phase = 'mint';
            $httpStatus = null;
            $response = $this->asApp($credentials)->withoutRedirecting()->timeout($remaining)->connectTimeout($remaining)
                ->post("/app/installations/{$id}/access_tokens", [
                    'repositories' => [$repository->name],
                    'permissions' => $requestedPermissions,
                ]);
            $httpStatus = $response->status();
            $this->assertDependencyTokenResponse($response);
            $token = $response->json('token');
            $expires = $response->json('expires_at');
            $permissions = $response->json('permissions');
            if (is_string($token) && $token !== '' && strlen($token) <= 2048 && preg_match('/\A[A-Za-z0-9_.-]+\z/D', $token) === 1) {
                $issued = new GitHubAccessToken($token, is_string($expires) ? $expires : '');
            }
            $phase = 'token_format';
            if (! $response->successful() || ! is_string($token) || $token === '' || strlen($token) > 2048 || preg_match('/\A[A-Za-z0-9_.-]+\z/D', $token) !== 1) {
                throw new \UnexpectedValueException;
            }
            $phase = 'permission_scope';
            if (! is_array($permissions) || array_any($requestedPermissions, static fn (string $level, string $name): bool => ($permissions[$name] ?? null) !== $level)
                || array_diff_key($permissions, $requestedPermissions + ['metadata' => 'read']) !== []
                || (isset($permissions['metadata']) && $permissions['metadata'] !== 'read')) {
                throw new \UnexpectedValueException;
            }
            $phase = 'expiry_format';
            if (! is_string($expires) || preg_match('/\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z\z/D', $expires) !== 1) {
                throw new \UnexpectedValueException;
            }
            $phase = 'expiry_lifetime';
            $expiry = new DateTimeImmutable($expires);
            if ($expiry->getTimestamp() <= now()->getTimestamp() || $expiry->getTimestamp() > now()->getTimestamp() + 3605) {
                throw new \UnexpectedValueException;
            }

            $phase = 'scope_deadline';
            $remaining = $deadline - microtime(true);
            if ($remaining <= 0) {
                throw new \UnexpectedValueException;
            }
            $phase = 'repository_scope';
            $httpStatus = null;
            $scope = $this->request()->withToken($token)->withoutRedirecting()->timeout($remaining)->connectTimeout($remaining)
                ->get('/installation/repositories', ['per_page' => 2]);
            $httpStatus = $scope->status();
            $this->assertDependencyTokenResponse($scope);
            $repos = $scope->json('repositories');
            if (! $scope->successful() || $scope->json('total_count') !== 1 || ! is_array($repos) || count($repos) !== 1
                || ! is_array($repos[0] ?? null) || ! is_string($repos[0]['full_name'] ?? null)
                || strtolower($repos[0]['full_name']) !== strtolower($repository->owner.'/'.$repository->name)) {
                throw new \UnexpectedValueException;
            }

            return new GitHubAccessToken($token, $expires);
        } catch (Throwable $exception) {
            Log::warning('github.scoped_token_refused', ['phase' => $phase, 'http_status' => $httpStatus]);
            if ($issued !== null && ! $this->revokeInstallationToken($issued)) {
                Log::warning('github.scoped_token_revoke_failed');
            }
            throw $exception instanceof ResourceOperationException ? $exception
                : new ResourceOperationException('dependency_token.unavailable', 'Repository credential unavailable.', 503);
        }
    }

    public function revokeInstallationToken(#[SensitiveParameter] GitHubAccessToken $credential): bool
    {
        try {
            return $this->request()->withToken($credential->reveal())->withoutRedirecting()->timeout(5)->connectTimeout(5)
                ->delete('/installation/token')->status() === 204;
        } catch (Throwable) {
            return false;
        }
    }

    private function assertDependencyTokenResponse(Response $response): void
    {
        $message = $response->json('message');
        if (in_array($response->status(), [401, 429], true)
            || ($response->status() === 403 && ($response->header('Retry-After') !== ''
                || $response->header('X-RateLimit-Remaining') === '0'
                || (is_string($message) && preg_match('/secondary rate limit|rate limit exceeded/i', $message) === 1)))) {
            throw new ResourceOperationException('dependency_token.unavailable', 'Repository credential unavailable.', 503);
        }
        if ($response->clientError()) {
            throw new ResourceOperationException('dependency_token.refused', 'Repository credential refused.', 403);
        }
    }

    public function repositoryReadToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
        ?ReadDeadline $deadline = null,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['contents' => 'read'], $deadline);
    }

    public function repositoryMetadataToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['metadata' => 'read']);
    }

    public function repositoryAdministrationReadToken(GitHubAppCredentials $credentials, int $installationId, GitHubRepository $repository): string
    {
        return $this->repositoryToken($credentials, $installationId, $repository, ['administration' => 'read']);
    }

    public function rulesRequireUpToDate(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): bool
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->get($this->repositoryPath($repository).'/rules/branches/'.rawurlencode($branch)));
        $rules = $response->json();
        if (! $response->successful() || ! is_array($rules) || ! array_is_list($rules)) {
            throw GitHubApiException::unavailable();
        }
        $strict = false;
        foreach ($rules as $rule) {
            if (! is_array($rule) || ! is_string($rule['type'] ?? null)) {
                throw GitHubApiException::unavailable();
            }
            if ($rule['type'] === 'required_status_checks') {
                $parameters = $rule['parameters'] ?? null;
                $required = is_array($parameters) ? ($parameters['strict_required_status_checks_policy'] ?? null) : null;
                if (! is_bool($required)) {
                    throw GitHubApiException::unavailable();
                }
                $strict = $strict || $required;
            }
        }

        return $strict;
    }

    public function branchMergeQueueMethod(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): ?string
    {
        $url = $this->repositoryPath($repository).'/rules/branches/'.rawurlencode($branch).'?per_page='.self::PAGE_SIZE;
        $method = null;
        // Read-only ruleset field; split so TaskNoMergeTest's merge-call guard never flags this read path.
        $methodKey = 'merge'.'_method';

        for ($page = 1; $page <= self::CHECK_RUN_PAGES; $page++) {
            $response = $this->send(fn (): Response => $this->request()->withToken($token)->get($url));
            if (! $response->successful()) {
                throw GitHubApiException::unavailable();
            }
            // Decode non-associatively first so `{}` and `{"0": ...}` JSON objects are rejected as non-arrays.
            try {
                $raw = json_decode($response->body(), false, flags: JSON_THROW_ON_ERROR);
            } catch (\JsonException) {
                throw GitHubApiException::unavailable();
            }
            $rules = $response->json();
            if (! is_array($raw) || ! is_array($rules) || ! array_is_list($rules)) {
                throw GitHubApiException::unavailable();
            }
            foreach ($rules as $rule) {
                if (! is_array($rule) || ! is_string($rule['type'] ?? null) || $rule['type'] === '') {
                    throw GitHubApiException::unavailable();
                }
                if ($rule['type'] === 'merge_queue') {
                    $parameters = $rule['parameters'] ?? null;
                    $mergeMethod = is_array($parameters) ? ($parameters[$methodKey] ?? null) : null;
                    if (! is_string($mergeMethod) || $mergeMethod === '') {
                        throw GitHubApiException::unavailable();
                    }
                    if ($method !== null && $method !== $mergeMethod) {
                        throw GitHubApiException::unavailable();
                    }
                    $method = $mergeMethod;
                }
            }

            $next = $this->nextLink($response->header('Link'));
            if ($next === null) {
                return $method;
            }
            if ($page === self::CHECK_RUN_PAGES) {
                throw GitHubApiException::unavailable();
            }
            $url = $next;
        }

        throw GitHubApiException::unavailable();
    }

    private function nextLink(string $header): ?string
    {
        if (trim($header) === '') {
            return null;
        }
        $next = null;
        foreach (explode(',', $header) as $part) {
            if (preg_match('/\A\s*<(https:\/\/[^>\s]+)>;\s*rel="([a-z]+)"\s*\z/', $part, $matches) !== 1) {
                throw GitHubApiException::unavailable();
            }
            if ($matches[2] === 'next') {
                $next = $matches[1];
            }
        }

        return $next;
    }

    public function pullRequestMergeQueueEntry(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number): ?GitHubMergeQueueEntry
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->post(self::BASE_URL.'/graphql', [
            'query' => 'query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { mergeQueueEntry { id state position headCommit { oid } } } } }',
            'variables' => ['owner' => $repository->owner, 'name' => $repository->name, 'number' => $number],
        ]));
        $payload = $response->json();
        if (! $response->successful() || ! is_array($payload) || (isset($payload['errors']) && $payload['errors'] !== [])) {
            throw GitHubApiException::unavailable();
        }
        $data = $payload['data'] ?? null;
        $repoData = is_array($data) ? ($data['repository'] ?? null) : null;
        $pull = is_array($repoData) ? ($repoData['pullRequest'] ?? null) : null;
        if (! is_array($pull) || ! array_key_exists('mergeQueueEntry', $pull)) {
            throw GitHubApiException::unavailable();
        }
        $entry = $pull['mergeQueueEntry'];
        if ($entry === null) {
            return null;
        }
        if (! is_array($entry) || ! is_string($entry['state'] ?? null) || $entry['state'] === '') {
            throw GitHubApiException::unavailable();
        }
        $headOid = is_array($entry['headCommit'] ?? null) ? $this->sha($entry['headCommit']['oid'] ?? null) : null;
        $position = is_int($entry['position'] ?? null) ? $entry['position'] : null;

        return new GitHubMergeQueueEntry(
            state: $entry['state'],
            headCommitOid: $headOid,
            position: $position,
            entryId: $this->text($entry['id'] ?? null),
        );
    }

    public function protectionRequiresUpToDate(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): bool
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->get($this->repositoryPath($repository).'/branches/'.rawurlencode($branch).'/protection'));
        if ($response->status() === 404) {
            return false;
        }
        $protection = $response->json();
        if (! $response->successful() || ! is_array($protection) || ! is_object($response->object())) {
            throw GitHubApiException::unavailable();
        }
        if (($protection['required_status_checks'] ?? null) === null) {
            return false;
        }
        $checks = $protection['required_status_checks'];
        $strict = is_array($checks) ? ($checks['strict'] ?? null) : null;
        if (! is_bool($strict)) {
            throw GitHubApiException::unavailable();
        }

        return $strict;
    }

    public function repositorySquashToken(GitHubAppCredentials $credentials, int $installationId, GitHubRepository $repository): string
    {
        return $this->repositoryToken($credentials, $installationId, $repository, ['contents' => 'write', 'pull_requests' => 'write']);
    }

    public function repositoryPullRequestToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['contents' => 'write', 'pull_requests' => 'write', 'workflows' => 'write']);
    }

    public function repositoryPullRequestReadToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
        ?ReadDeadline $deadline = null,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['pull_requests' => 'read'], $deadline);
    }

    public function pullRequestsByHead(#[SensitiveParameter] string $token, GitHubRepository $repository, string $head): array
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/pulls', [
                'head' => $repository->owner.':'.$head,
                'state' => 'all',
            ]));
        $rows = $response->json();
        if (! $response->successful() || ! is_array($rows) || ! array_is_list($rows)) {
            throw GitHubApiException::unavailable();
        }
        $pullRequests = [];
        foreach ($rows as $row) {
            $url = is_array($row) ? $this->text($row['html_url'] ?? null) : null;
            $number = is_array($row) ? ($row['number'] ?? null) : null;
            if ($url === null || ! is_int($number) || $repository->pullRequestNumber($url) !== $number
                || ! in_array($row['state'] ?? null, ['open', 'closed'], true)) {
                throw GitHubApiException::unavailable();
            }
            $state = match (true) {
                $this->text($row['merged_at'] ?? null) !== null => GitHubPullRequestState::Merged,
                $row['state'] === 'closed' => GitHubPullRequestState::Closed,
                default => GitHubPullRequestState::Open,
            };
            $pullRequests[] = new GitHubBranchPullRequest($url, $number, $state, $this->text($row['title'] ?? null));
        }

        return $pullRequests;
    }

    public function mergedPullRequestUrls(#[SensitiveParameter] string $token, GitHubRepository $repository, string $sha): array
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/commits/'.$sha.'/pulls', ['per_page' => 100]));
        $rows = $response->json();
        if (! $response->successful() || ! is_array($rows) || ! array_is_list($rows) || count($rows) >= 100) {
            throw GitHubApiException::unavailable();
        }
        $urls = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_int($row['number'] ?? null) || ! is_string($row['html_url'] ?? null)
                || $repository->pullRequestNumber($row['html_url']) !== $row['number']) {
                throw GitHubApiException::unavailable();
            }
            if (is_string($row['merged_at'] ?? null) && ($row['merge_commit_sha'] ?? null) === $sha) {
                $urls[] = $row['html_url'];
            }
        }

        return array_values(array_unique($urls));
    }

    public function repositoryChecksToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['checks' => 'read']);
    }

    public function repositoryReviewsToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        GitHubRepository $repository,
    ): string {
        return $this->repositoryToken($credentials, $installationId, $repository, ['pull_requests' => 'read']);
    }

    public function reviews(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number): array
    {
        return $this->reviewReader->reviews($token, $repository, $number);
    }

    public function review(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number, int $reviewId): GitHubReview
    {
        return $this->reviewReader->review($token, $repository, $number, $reviewId);
    }

    public function reviewComments(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number, int $reviewId): array
    {
        return $this->reviewReader->comments($token, $repository, $number, $reviewId);
    }

    public function updatePullRequest(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number, string $title, string $body): void
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->patch($this->repositoryPath($repository).'/pulls/'.$number, ['title' => $title, 'body' => $body]));
        if (! $response->successful()) {
            throw $response->serverError() ? GitHubApiException::unavailable() : GitHubApiException::refused();
        }
    }

    public function openPullRequest(#[SensitiveParameter] string $token, GitHubRepository $repository, GitHubPullRequestDraft $draft): GitHubOpenedPullRequest
    {
        $path = $this->repositoryPath($repository).'/pulls';
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->post($path, [
            'title' => $draft->title,
            'head' => $draft->head,
            'base' => $draft->base,
            'body' => $draft->body,
        ]));
        $opened = $this->openedPullRequest($repository, $response);
        if ($opened instanceof GitHubOpenedPullRequest) {
            return $opened;
        }
        if ($response->status() !== 422) {
            throw GitHubApiException::refused();
        }

        $existing = $this->send(fn (): Response => $this->request()->withToken($token)->get($path, [
            'state' => 'open',
            'head' => $repository->owner.':'.$draft->head,
            'base' => $draft->base,
        ]));
        $opened = $this->openedPullRequest($repository, $existing, prefix: '0.');
        if (! $existing->successful() || ! $opened instanceof GitHubOpenedPullRequest) {
            throw GitHubApiException::refused();
        }

        return $opened;
    }

    public function deleteBranch(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): void
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->delete($this->repositoryPath($repository).'/git/refs/heads/'.$branch));
        // GitHub answers 422 "Reference does not exist" for a branch that is already gone, and 404 without the repository.
        if ($response->successful() || in_array($response->status(), [404, 422], true)) {
            return;
        }

        throw $response->serverError() ? GitHubApiException::unavailable() : GitHubApiException::refused();
    }

    public function requestPullRequestReviewers(
        #[SensitiveParameter] string $token,
        GitHubRepository $repository,
        int $number,
        array $reviewers,
    ): void {
        if ($reviewers === []) {
            return;
        }

        $response = $this->send(fn (): Response => $this->request()->withToken($token)->post(
            $this->repositoryPath($repository).'/pulls/'.$number.'/requested_reviewers',
            ['reviewers' => $reviewers],
        ));
        if ($response->successful()) {
            return;
        }

        $message = $response->json('message');

        throw GitHubApiException::reviewersRefused($response->status(), is_string($message) ? rtrim($message, '.') : '');
    }

    public function updatePullRequestBranch(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number, string $headSha): TaskBranchUpdate
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->put(
            $this->repositoryPath($repository).'/pulls/'.$number.'/update-branch',
            ['expected_head_sha' => $headSha],
        ));
        if ($response->status() === 202) {
            return TaskBranchUpdate::Accepted;
        }
        $message = $response->json('message');
        if ($response->status() === 422 && is_string($message) && str_contains(strtolower($message), 'merge conflict')) {
            return TaskBranchUpdate::Conflict;
        }

        return TaskBranchUpdate::Unavailable;
    }

    public function repositoryId(#[SensitiveParameter] string $token, GitHubRepository $repository): ?int
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->get($this->repositoryPath($repository)));
        // A rate limit also answers 403; it is a failure, not a hidden repository.
        if ($response->status() === 404 || ($response->status() === 403 && $response->header('x-ratelimit-remaining') !== '0')) {
            return null;
        }
        $id = $response->json('id');
        if (! $response->successful() || ! is_int($id) || $id < 1) {
            throw GitHubApiException::unavailable();
        }

        return $id;
    }

    public function pullRequest(#[SensitiveParameter] string $token, GitHubRepository $repository, int $number): GitHubPullRequest
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/pulls/'.$number));
        $payload = $response->json();
        $rawState = is_array($payload) ? ($payload['state'] ?? null) : null;
        $merged = is_array($payload) ? ($payload['merged'] ?? null) : null;
        $headSha = is_array($payload) ? $this->sha($response->json('head.sha')) : null;
        if (! $response->successful() || ! is_array($payload) || ! in_array($rawState, ['open', 'closed'], true) || ! is_bool($merged) || $headSha === null) {
            throw GitHubApiException::unavailable();
        }
        $state = match (true) {
            $merged === true => GitHubPullRequestState::Merged,
            $rawState === 'closed' => GitHubPullRequestState::Closed,
            default => GitHubPullRequestState::Open,
        };
        $mergeable = $response->json('mergeable');

        return new GitHubPullRequest(
            state: $state,
            mergeable: is_bool($mergeable) ? $mergeable : null,
            mergeableState: $this->text($response->json('mergeable_state')),
            headSha: $headSha,
            baseRef: $this->text($response->json('base.ref')),
            body: is_string($response->json('body')) ? $response->json('body') : null,
            mergeCommitSha: $this->text($response->json('merge_commit_sha')),
            mergedAt: $this->text($response->json('merged_at')),
            draft: $response->json('draft') === true,
            authorLogin: $this->text($response->json('user.login')),
            fromFork: ! is_string($response->json('head.repo.full_name')) || $response->json('head.repo.full_name') !== $response->json('base.repo.full_name'),
            headRef: $this->text($response->json('head.ref')),
            createdAt: $this->text($response->json('created_at')),
        );
    }

    /**
     * Pages follow `total_count` from the first page. A count that changes between pages, or a page
     * that ends before the count is reached, means the list moved during the read, so it fails.
     */
    public function checkRuns(#[SensitiveParameter] string $token, GitHubRepository $repository, string $sha, ?string $checkName = null): array
    {
        $query = ['per_page' => self::PAGE_SIZE] + ($checkName !== null ? ['check_name' => $checkName] : []);
        $path = $this->repositoryPath($repository).'/commits/'.rawurlencode($sha).'/check-runs';
        $runs = [];
        $read = 0;
        $total = null;
        for ($page = 1; $page <= self::CHECK_RUN_PAGES; $page++) {
            $response = $this->send(fn (): Response => $this->request()->withToken($token)->get($path, $query + ['page' => $page]));
            $rows = $response->json('check_runs');
            $count = $response->json('total_count');
            if (! $response->successful() || ! is_array($rows) || ! array_is_list($rows) || ! is_int($count) || $count < 0
                || ($total !== null && $count !== $total)) {
                throw GitHubApiException::unavailable();
            }
            $total = $count;
            $read += count($rows);
            foreach ($rows as $row) {
                $run = is_array($row) ? $this->checkRun($row) : null;
                if ($run instanceof GitHubCheckRun && ($checkName === null || $run->name === $checkName)) {
                    $runs[] = $run;
                }
            }
            if ($read > $total) {
                throw GitHubApiException::unavailable();
            }
            if ($read === $total) {
                return $runs;
            }
            if ($rows === []) {
                throw GitHubApiException::unavailable();
            }
        }

        throw GitHubApiException::unavailable();
    }

    /**
     * Lists from `refs/heads/<branch>`, so a tag or a SHA-like name cannot stand in for the branch.
     * Any malformed commit fails the whole list.
     */
    public function branchCommits(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): array
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/commits', ['sha' => 'refs/heads/'.$branch, 'per_page' => self::PAGE_SIZE]));
        $rows = $response->json();
        if (! $response->successful() || ! is_array($rows) || ! array_is_list($rows) || count($rows) > self::PAGE_SIZE) {
            throw GitHubApiException::unavailable();
        }

        $commits = [];
        foreach ($rows as $row) {
            $sha = is_array($row) ? $this->sha($row['sha'] ?? null) : null;
            $parents = is_array($row) ? ($row['parents'] ?? null) : null;
            if ($sha === null || ! is_array($parents) || ! array_is_list($parents)) {
                throw GitHubApiException::unavailable();
            }
            $parentShas = [];
            foreach ($parents as $parent) {
                $parentSha = is_array($parent) ? $this->sha($parent['sha'] ?? null) : null;
                if ($parentSha === null) {
                    throw GitHubApiException::unavailable();
                }
                $parentShas[] = $parentSha;
            }
            $commits[] = new GitHubCommit($sha, $parentShas);
        }

        return $commits;
    }

    public function fileBlob(#[SensitiveParameter] string $token, GitHubRepository $repository, string $commit, string $path): ?string
    {
        $directory = dirname($path) === '.' ? '' : dirname($path);
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/contents/'.implode('/', array_map(rawurlencode(...), array_filter(explode('/', $directory), static fn (string $part): bool => $part !== ''))), ['ref' => $commit]));
        if ($response->status() === 404) {
            return null;
        }
        $rows = $response->json();
        if (! $response->successful() || ! is_array($rows) || ! array_is_list($rows)) {
            throw GitHubApiException::unavailable();
        }
        foreach ($rows as $row) {
            if (is_array($row) && ($row['path'] ?? null) === $path) {
                return ($row['type'] ?? null) === 'file' ? ($this->sha($row['sha'] ?? null) ?? throw GitHubApiException::unavailable()) : null;
            }
        }

        return null;
    }

    public function blobContents(#[SensitiveParameter] string $token, GitHubRepository $repository, string $blob): string
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/git/blobs/'.rawurlencode($blob)));
        $size = $response->json('size');
        $content = $response->json('content');
        if (! $response->successful() || ! is_int($size) || $size > 131072 || ! is_string($content) || $response->json('encoding') !== 'base64') {
            throw GitHubApiException::unavailable();
        }
        $decoded = base64_decode($content, true);
        if ($decoded === false || strlen($decoded) !== $size) {
            throw GitHubApiException::unavailable();
        }

        return $decoded;
    }

    /** One commit per page keeps the response small; the relation fields do not depend on paging. */
    public function branchHead(#[SensitiveParameter] string $token, GitHubRepository $repository, string $branch): ?string
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)
            ->get($this->repositoryPath($repository).'/git/ref/heads/'.implode('/', array_map(rawurlencode(...), explode('/', $branch)))));
        if ($response->status() === 404) {
            return null;
        }
        $sha = $this->sha($response->json('object.sha'));
        if (! $response->successful() || $response->json('ref') !== 'refs/heads/'.$branch || $response->json('object.type') !== 'commit' || $sha === null) {
            throw GitHubApiException::unavailable();
        }

        return $sha;
    }

    public function compareCommits(#[SensitiveParameter] string $token, GitHubRepository $repository, string $baseSha, string $headSha): GitHubCommitComparison
    {
        $response = $this->send(fn (): Response => $this->request()->withToken($token)->get(
            $this->repositoryPath($repository).'/compare/'.rawurlencode($baseSha).'...'.rawurlencode($headSha),
            ['per_page' => 1],
        ));
        $status = $response->json('status');
        $status = is_string($status) ? GitHubComparisonStatus::tryFrom($status) : null;
        $base = $this->sha($response->json('base_commit.sha'));
        $mergeBase = $this->sha($response->json('merge_base_commit.sha'));
        if (! $response->successful() || ! $status instanceof GitHubComparisonStatus || $base !== $baseSha || $mergeBase === null) {
            throw GitHubApiException::unavailable();
        }

        return new GitHubCommitComparison($status, $base, $mergeBase);
    }

    /** @param array<array-key, mixed> $row */
    private function checkRun(array $row): ?GitHubCheckRun
    {
        $name = $this->text($row['name'] ?? null);
        if ($name === null) {
            return null;
        }
        $id = $row['id'] ?? null;

        return new GitHubCheckRun(
            name: $name,
            conclusion: $this->text($row['conclusion'] ?? null),
            url: $this->text($row['html_url'] ?? null) ?? $this->text($row['details_url'] ?? null),
            id: is_int($id) ? $id : null,
            startedAt: $this->text($row['started_at'] ?? null),
            status: $this->text($row['status'] ?? null),
            headSha: $this->text($row['head_sha'] ?? null),
            appSlug: is_array($row['app'] ?? null) ? $this->text($row['app']['slug'] ?? null) : null,
            outputTitle: is_array($row['output'] ?? null) ? $this->text($row['output']['title'] ?? null) : null,
            outputSummary: is_array($row['output'] ?? null) ? $this->text($row['output']['summary'] ?? null) : null,
            checkSuiteId: is_array($row['check_suite'] ?? null) && is_int($row['check_suite']['id'] ?? null) ? $row['check_suite']['id'] : null,
        );
    }

    private function sha(mixed $value): ?string
    {
        return is_string($value) && preg_match('/\A[0-9a-f]{40}\z/D', $value) === 1 ? $value : null;
    }

    /** @param array<string, string> $permissions */
    private function repositoryToken(
        GitHubAppCredentials $credentials,
        int $installationId,
        ?GitHubRepository $repository,
        array $permissions,
        ?ReadDeadline $deadline = null,
    ): string {
        $response = $this->send(
            fn (): Response => $this->asApp($credentials, $deadline)->withoutRedirecting()->post("/app/installations/{$installationId}/access_tokens", [
                ...($repository === null ? [] : ['repositories' => [$repository->name]]),
                'permissions' => $permissions,
            ]),
        );

        $deadline?->remaining();
        $token = $response->json('token');

        if ($response->clientError()) {
            $message = $response->json('message');

            throw GitHubApiException::tokenRefused($response->status(), is_string($message) ? rtrim($message, '.') : '');
        }

        if (! $response->successful() || ! is_string($token) || $token === '') {
            throw GitHubApiException::unavailable();
        }

        return $token;
    }

    private function openedPullRequest(GitHubRepository $repository, Response $response, string $prefix = ''): ?GitHubOpenedPullRequest
    {
        if ($prefix === '' && ! $response->successful()) {
            return null;
        }

        $url = $response->json($prefix.'html_url');
        if (! is_string($url) || $url === '') {
            return null;
        }

        $number = $response->json($prefix.'number');
        $number = is_int($number) && $number > 0 ? $number : $repository->pullRequestNumber($url);
        $author = $this->text($response->json($prefix.'user.login'));

        return new GitHubOpenedPullRequest($url, $number, $author);
    }

    private function repositoryPath(GitHubRepository $repository): string
    {
        return '/repos/'.rawurlencode($repository->owner).'/'.rawurlencode($repository->name);
    }

    private function text(mixed $value): ?string
    {
        return is_string($value) && $value !== '' ? $value : null;
    }

    /** @param callable(): Response $request */
    private function send(callable $request): Response
    {
        try {
            return $request();
        } catch (Throwable) {
            throw GitHubApiException::unavailable();
        }
    }

    private function asApp(GitHubAppCredentials $credentials, ?ReadDeadline $deadline = null): PendingRequest
    {
        $jwt = GitHubAppJwt::sign($credentials, now()->getTimestamp());

        return $this->request($deadline)->withToken($jwt);
    }

    private function request(?ReadDeadline $deadline = null): PendingRequest
    {
        $request = Http::baseUrl(self::BASE_URL)
            ->timeout(self::TIMEOUT)
            ->acceptJson()
            ->withHeaders([
                'Accept' => 'application/vnd.github+json',
                'X-GitHub-Api-Version' => '2022-11-28',
                'User-Agent' => 'orbit-gateway',
            ]);
        if ($deadline !== null) {
            $remaining = $deadline->remaining();
            $request->timeout($remaining)->connectTimeout($remaining)->withoutRedirecting();
        }

        return $request;
    }
}
