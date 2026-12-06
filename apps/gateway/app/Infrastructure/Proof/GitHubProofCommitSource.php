<?php

declare(strict_types=1);

namespace App\Infrastructure\Proof;

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubComparisonStatus;
use App\Domain\GitHub\GitHubReadFailure;
use App\Domain\GitHub\GitHubReadFailureKind;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubReviewOverflowException;
use App\Domain\Proof\ProofChangedFile;
use App\Domain\Proof\ProofChangedFiles;
use App\Domain\Proof\ProofCommitRange;
use App\Domain\Proof\ProofCommitSource;
use App\Domain\Proof\ProofPullRequest;
use App\Domain\Proof\ProofSettings;
use App\Infrastructure\GitHub\GitHubActionsReader;
use Carbon\CarbonImmutable;
use Illuminate\Container\Attributes\Scoped;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Sleep;
use PharData;
use ReflectionClass;
use SensitiveParameter;
use Throwable;

/** Reads the proof repository through the Gateway GitHub App. Every read is a GitHub API call; no code is fetched. One instance per request, so each token is minted once. */
#[Scoped]
final class GitHubProofCommitSource implements ProofCommitSource
{
    private const string BASE_URL = 'https://api.github.com';

    private const int PAGE_SIZE = 100;

    /** GitHub lists at most 300 files of a comparison, on its first page. */
    private const int COMPARE_FILES = 300;

    /** Seconds of the pause before the one retry of a transient read. */
    private const int RetryPauseSeconds = 2;

    private const int ReadTimeoutSeconds = 10;

    /** @var array<string,string> One token per permission set, for the life of this request. */
    private array $tokens = [];

    /** Whether this request spent its one retry of a transient read. */
    private bool $retried = false;

    public function __construct(private readonly GitHubAppStore $store, private readonly GitHubApi $github, private readonly ProofSettings $settings, private readonly GitHubActionsReader $actions) {}

    public function commitExists(string $sha): bool
    {
        $response = $this->get($this->contentsToken(), 'commit', $this->path('/commits/'.$sha), expected: [404, 422]);
        if ($response->status() !== 200) {
            return false;
        }

        return $response->json('sha') === $sha;
    }

    public function branchesWithHead(string $sha): array
    {
        $rows = $this->rows($this->get($this->contentsToken(), 'commit branches', $this->path('/commits/'.$sha.'/branches-where-head')));

        return array_values(array_filter(array_map(static fn (mixed $row): ?string => is_array($row) && is_string($row['name'] ?? null) ? $row['name'] : null, $rows)));
    }

    public function pullRequestsWithHead(string $sha): array
    {
        $rows = $this->rows($this->get($this->token('pulls', fn (GitHubAppCredentials $c, int $i, GitHubRepository $r): string => $this->github->repositoryPullRequestReadToken($c, $i, $r)),
            'commit pull requests', $this->path('/commits/'.$sha.'/pulls'), ['per_page' => self::PAGE_SIZE]));
        $pullRequests = [];
        foreach ($rows as $row) {
            $number = is_array($row) ? ($row['number'] ?? null) : null;
            $head = is_array($row) && is_array($row['head'] ?? null) ? ($row['head']['sha'] ?? null) : null;
            if (! is_int($number) || ! is_string($head) || ! is_string($row['state'] ?? null) || ! is_array($row['labels'] ?? null)) {
                throw GitHubApiException::unavailable();
            }
            $labels = array_values(array_filter(array_map(static fn (mixed $label): ?string => is_array($label) && is_string($label['name'] ?? null) ? $label['name'] : null, $row['labels'])));
            $pullRequests[] = new ProofPullRequest($number, $row['state'] === 'open', $head, $labels);
        }

        return $pullRequests;
    }

    public function canWrite(string $login): bool
    {
        $response = $this->get($this->token('metadata', fn (GitHubAppCredentials $c, int $i, GitHubRepository $r): string => $this->github->repositoryMetadataToken($c, $i, $r)),
            'collaborator permission', $this->path('/collaborators/'.rawurlencode($login).'/permission'), expected: [404]);
        if ($response->status() !== 200) {
            return false;
        }

        return in_array($response->json('permission'), ['admin', 'write'], true) || in_array($response->json('role_name'), ['admin', 'maintain', 'write'], true);
    }

    public function reviews(int $pullRequest): array
    {
        try {
            return $this->github->reviews($this->token('reviews', fn (GitHubAppCredentials $c, int $i, GitHubRepository $r): string => $this->github->repositoryReviewsToken($c, $i, $r)),
                $this->settings->repository(), $pullRequest);
        } catch (GitHubReviewOverflowException) {
            throw GitHubApiException::unavailable();
        }
    }

    public function changes(string $sha): ProofChangedFiles
    {
        $response = $this->get($this->contentsToken(), 'comparison', $this->path('/compare/'.rawurlencode($this->settings->baseBranch()).'...'.$sha), ['per_page' => 1]);

        return $this->comparisonFiles($response);
    }

    public function range(string $from, string $to): ?ProofCommitRange
    {
        $response = $this->get($this->contentsToken(), 'comparison', $this->path('/compare/'.$from.'...'.$to), ['per_page' => 1], [404, 422]);
        if ($response->status() !== 200) {
            return null;
        }
        $status = GitHubComparisonStatus::tryFrom(is_string($response->json('status')) ? $response->json('status') : '')
            ?? throw GitHubApiException::unavailable();

        return new ProofCommitRange($status, $this->comparisonFiles($response));
    }

    public function history(string $base, string $head, array $present = []): ?array
    {
        $parents = [];
        $total = null;
        for ($page = 1; ; $page++) {
            $response = $this->get($this->contentsToken(), 'comparison', $this->path('/compare/'.$base.'...'.$head), ['per_page' => self::PAGE_SIZE, 'page' => $page], [404, 422]);
            if ($response->status() !== 200) {
                return null;
            }
            $status = $response->json('status');
            if (! in_array($status, ['ahead', 'identical', 'behind', 'diverged'], true)) {
                throw GitHubApiException::unavailable();
            }
            if (! in_array($status, ['ahead', 'identical'], true) || $response->json('merge_base_commit.sha') !== $base) {
                return null;
            }
            $count = $response->json('total_commits');
            $rows = $response->json('commits');
            if (! is_int($count) || $count < 0 || ($total !== null && $total !== $count) || ! is_array($rows) || ! array_is_list($rows)
                || count($rows) !== min(self::PAGE_SIZE, $count - count($parents))) {
                throw GitHubApiException::unavailable();
            }
            $total = $count;
            foreach ($rows as $row) {
                $sha = is_array($row) ? ($row['sha'] ?? null) : null;
                $rowParents = is_array($row) ? ($row['parents'] ?? null) : null;
                $shas = [];
                foreach (is_array($rowParents) && array_is_list($rowParents) ? $rowParents : [] as $parent) {
                    $parentSha = is_array($parent) ? ($parent['sha'] ?? null) : null;
                    if (! is_string($parentSha) || preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $parentSha) !== 1) {
                        throw GitHubApiException::unavailable();
                    }
                    $shas[] = $parentSha;
                }
                if (! is_string($sha) || preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $sha) !== 1 || $shas === []
                    || $sha === $base || array_key_exists($sha, $parents)) {
                    throw GitHubApiException::unavailable();
                }
                // A merge commit's own diff is left out: it holds the merged line's changes.
                $parents[$sha] = count($shas) === 1 ? $shas[0] : null;
            }
            if (count($parents) === $total) {
                break;
            }
        }
        if (($base === $head && $parents !== []) || ($base !== $head && ! array_key_exists($head, $parents))) {
            throw GitHubApiException::unavailable();
        }
        $history = [];
        foreach ($parents as $sha => $parent) {
            if ($parent === null) {
                continue;
            }
            $range = $this->range($parent, $sha);
            if ($range === null || $range->changes->mergeBase !== $parent) {
                throw GitHubApiException::unavailable();
            }
            $changes = $range->changes;
            $missing = $changes->complete ? [] : array_diff($present, $changes->paths());
            if ($missing !== []) {
                // A surviving path omitted by GitHub keeps its earlier mapping only if this commit actually changed it.
                $before = $this->fileEntries($parent, $missing);
                $after = $this->fileEntries($sha, $missing);
                $files = $changes->files;
                foreach ($missing as $path) {
                    if (($before[$path] ?? null) !== ($after[$path] ?? null)) {
                        $status = ! isset($before[$path]) ? 'added' : (! isset($after[$path]) ? 'removed' : 'modified');
                        $files[] = new ProofChangedFile($path, $status);
                    }
                }
                $changes = new ProofChangedFiles($parent, $files, false);
            }
            $history[$sha] = $changes;
        }

        return $history;
    }

    /**
     * @param  array<int,string>  $paths
     * @return array<string,array{string,string}> Git object and mode of each file present at this revision
     */
    private function fileEntries(string $revision, array $paths): array
    {
        $entries = [];
        $trees = [];
        foreach ($paths as $path) {
            $tree = $revision;
            $segments = explode('/', $path);
            foreach ($segments as $index => $segment) {
                if (! isset($trees[$tree])) {
                    $listing = $this->tree($tree);
                    if ($listing['truncated']) {
                        throw GitHubApiException::unavailable();
                    }
                    $trees[$tree] = array_column($listing['tree'], null, 'path');
                }
                $entry = $trees[$tree][$segment] ?? null;
                if ($entry === null) {
                    break;
                }
                if (! is_string($entry['sha'] ?? null) || ! is_string($entry['mode'] ?? null) || ! is_string($entry['type'] ?? null)) {
                    throw GitHubApiException::unavailable();
                }
                if ($entry['type'] !== 'tree') {
                    if ($index === array_key_last($segments)) {
                        $entries[$path] = [$entry['sha'], $entry['mode']];
                    }
                    break;
                }
                $tree = $entry['sha'];
            }
        }

        return $entries;
    }

    private function comparisonFiles(Response $response): ProofChangedFiles
    {
        $mergeBase = $response->json('merge_base_commit.sha');
        $rows = $response->json('files');
        if (! is_string($mergeBase) || preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $mergeBase) !== 1 || ! is_array($rows) || ! array_is_list($rows) || count($rows) > self::COMPARE_FILES) {
            throw GitHubApiException::unavailable();
        }
        $files = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_string($row['filename'] ?? null) || ! is_string($row['status'] ?? null)) {
                throw GitHubApiException::unavailable();
            }
            $files[] = new ProofChangedFile($row['filename'], $row['status'], is_string($row['previous_filename'] ?? null) ? $row['previous_filename'] : null);
        }

        // GitHub gives no file total. A full first page may be truncated.
        return new ProofChangedFiles($mergeBase, $files, count($files) < self::COMPARE_FILES);
    }

    public function file(string $sha, string $path): ?string
    {
        $segments = explode('/', $path);
        $name = array_pop($segments);
        $tree = $sha;
        foreach ($segments as $segment) {
            $tree = $this->child($tree, $segment, 'tree');
            if ($tree === null) {
                return null;
            }
        }
        $blob = $this->child($tree, $name, 'blob');

        return $blob === null ? null : $this->github->blobContents($this->contentsToken(), $this->settings->repository(), $blob);
    }

    public function caseSelection(string $base, string $head): ?array
    {
        $temporary = null;
        try {
            $repository = $this->settings->repository();
            $token = $this->actions->token($repository);
            $name = 'proof-selection-'.$head;
            $listing = $this->actions->json($this->path('/actions/artifacts?').http_build_query(['name' => $name, 'per_page' => 100]), $token);
            $artifacts = $listing['artifacts'] ?? null;
            if (! is_array($artifacts)) {
                return null;
            }
            foreach ($artifacts as $artifact) {
                if (! is_array($artifact) || ($artifact['name'] ?? null) !== $name || ($artifact['expired'] ?? null) !== false
                    || ! is_int($artifact['id'] ?? null) || ! is_array($artifact['workflow_run'] ?? null)
                    || ! is_int($artifact['workflow_run']['id'] ?? null)
                    || ($artifact['workflow_run']['head_sha'] ?? null) !== $head) {
                    continue;
                }
                $run = $this->actions->json($this->path('/actions/runs/'.$artifact['workflow_run']['id']), $token);
                if (($run['path'] ?? null) !== '.github/workflows/ci.yml' || ($run['head_sha'] ?? null) !== $head
                    || ! in_array($run['event'] ?? null, ['pull_request', 'push', 'workflow_dispatch'], true)
                    || ! is_array($run['repository'] ?? null) || ($run['repository']['full_name'] ?? null) !== $repository->owner.'/'.$repository->name) {
                    continue;
                }
                $location = $this->actions->archiveLocation($repository, $artifact['id'], $token);
                $archive = $this->actions->body($location, null, 1048576);
                if (($artifact['digest'] ?? null) !== 'sha256:'.hash('sha256', $archive)) {
                    return null;
                }
                $temporary = tempnam(sys_get_temp_dir(), 'orbit-proof-selection-');
                if ($temporary === false || ! rename($temporary, $temporary.'.zip')) {
                    return null;
                }
                $temporary .= '.zip';
                if (file_put_contents($temporary, $archive) !== strlen($archive)) {
                    return null;
                }
                $zip = new PharData($temporary);
                if (count($zip) !== 1 || ! isset($zip['proof-selection.json']) || $zip['proof-selection.json']->getSize() > 1048576) {
                    return null;
                }
                $result = json_decode($zip['proof-selection.json']->getContent(), true);
                if (! is_array($result) || ($result['base'] ?? null) !== $base || ($result['head'] ?? null) !== $head) {
                    return null;
                }

                return $result;
            }
        } catch (Throwable) {
            // An unavailable or invalid plan must select the whole file, never a passing empty proof.
            return null;
        } finally {
            if (is_string($temporary) && is_file($temporary)) {
                unlink($temporary);
            }
        }

        return null;
    }

    public function proofPaths(string $sha): array
    {
        $tree = $this->child($sha, 'swamp', 'tree');
        $tree = $tree === null ? null : $this->child($tree, 'proof', 'tree');
        if ($tree === null) {
            return [];
        }
        $listing = $this->tree($tree, recursive: true);
        if ($listing['truncated']) {
            throw GitHubApiException::unavailable();
        }

        return array_values(array_map(static fn (array $entry): string => 'swamp/proof/'.$entry['path'],
            array_filter($listing['tree'], static fn (array $entry): bool => ($entry['type'] ?? null) === 'blob' && is_string($entry['path'] ?? null))));
    }

    /** The git SHA of one named entry of a tree, or null when the tree has none of that type. A cut listing fails. */
    private function child(string $tree, string $name, string $type): ?string
    {
        $listing = $this->tree($tree);
        if ($listing['truncated']) {
            throw GitHubApiException::unavailable();
        }
        foreach ($listing['tree'] as $entry) {
            if (($entry['path'] ?? null) === $name && ($entry['type'] ?? null) === $type && is_string($entry['sha'] ?? null)) {
                return $entry['sha'];
            }
        }

        return null;
    }

    /** @return array{tree: list<array<mixed>>, truncated: bool} */
    private function tree(string $sha, bool $recursive = false): array
    {
        $response = $this->get($this->contentsToken(), 'git tree', $this->path('/git/trees/'.$sha), $recursive ? ['recursive' => '1'] : []);
        $tree = $response->json('tree');
        if (! is_array($tree) || ! array_is_list($tree)) {
            throw GitHubApiException::unavailable();
        }

        return ['tree' => array_values(array_filter($tree, is_array(...))), 'truncated' => $response->json('truncated') === true];
    }

    private function contentsToken(): string
    {
        return $this->token('contents', fn (GitHubAppCredentials $c, int $i, GitHubRepository $r): string => $this->github->repositoryReadToken($c, $i, $r));
    }

    /** @param callable(GitHubAppCredentials, int, GitHubRepository): string $mint */
    private function token(string $kind, callable $mint): string
    {
        if (isset($this->tokens[$kind])) {
            return $this->tokens[$kind];
        }
        $credentials = $this->store->credentials() ?? throw new GitHubApiException('The Gateway GitHub App is not registered.');
        $repository = $this->settings->repository();
        $installation = $this->github->repositoryInstallation($credentials, $repository)
            ?? throw new GitHubApiException('The Gateway GitHub App is not installed on '.$repository->owner.'/'.$repository->name.'.');

        return $this->tokens[$kind] = $mint($credentials, $installation, $repository);
    }

    private function path(string $suffix): string
    {
        $repository = $this->settings->repository();

        return '/repos/'.rawurlencode($repository->owner).'/'.rawurlencode($repository->name).$suffix;
    }

    /**
     * One read. A transport error or a 5xx answer is read once more after a short pause, once for the life of this request (one
     * admission), so GitHub trouble adds at most RetryPauseSeconds + ReadTimeoutSeconds to it. Any answer other than 200 or an
     * `$expected` status fails with its reason; `$endpoint` names the read in that reason without its URL.
     *
     * @param  array<string,mixed>  $query
     * @param  list<int>  $expected
     */
    private function get(#[SensitiveParameter] string $token, string $endpoint, string $path, array $query = [], array $expected = []): Response
    {
        while (true) {
            try {
                $response = Http::baseUrl(self::BASE_URL)->timeout(self::ReadTimeoutSeconds)->withoutRedirecting()->withToken($token)->withHeaders([
                    'Accept' => 'application/vnd.github+json', 'X-GitHub-Api-Version' => '2022-11-28', 'User-Agent' => 'orbit-gateway',
                ])->get($path, $query);
                if ($response->status() === 200 || in_array($response->status(), $expected, true)) {
                    return $response;
                }
                $failure = self::failure($endpoint, $response);
            } catch (Throwable $exception) {
                // Only the class: the message of a transport error carries the URL.
                $failure = new GitHubReadFailure(GitHubReadFailureKind::Transient, $endpoint, transport: new ReflectionClass($exception)->getShortName());
            }
            if ($failure->kind !== GitHubReadFailureKind::Transient || $this->retried) {
                throw GitHubApiException::readFailed($failure);
            }
            $this->retried = true;
            Sleep::for(self::RetryPauseSeconds)->seconds();
        }
    }

    /** Why GitHub refused a read. A rate limit is a 429, or a 403 with no requests left, a Retry-After or a rate-limit message; the reset comes from those headers. */
    private static function failure(string $endpoint, Response $response): GitHubReadFailure
    {
        $status = $response->status();
        $retryAfter = $response->header('Retry-After');
        $remaining = $response->header('X-RateLimit-Remaining');
        $reset = $response->header('X-RateLimit-Reset');
        $message = $response->json('message');
        // A secondary limit may answer 403 with neither header; its message names the rate limit.
        if ($status === 429 || ($status === 403 && ($remaining === '0' || $retryAfter !== '' || (is_string($message) && stripos($message, 'rate limit') !== false)))) {
            $resetAt = match (true) {
                ctype_digit($retryAfter) => CarbonImmutable::now('UTC')->addSeconds((int) $retryAfter)->startOfSecond(),
                $remaining === '0' && ctype_digit($reset) => CarbonImmutable::createFromTimestampUTC((int) $reset),
                default => null,
            };

            return new GitHubReadFailure(GitHubReadFailureKind::RateLimited, $endpoint, $status, resetAt: $resetAt);
        }

        return new GitHubReadFailure(match (true) {
            $status >= 500 => GitHubReadFailureKind::Transient,
            in_array($status, [404, 422], true) => GitHubReadFailureKind::NotFound,
            default => GitHubReadFailureKind::Refused,
        }, $endpoint, $status);
    }

    /** @return list<mixed> */
    private function rows(Response $response): array
    {
        $rows = $response->json();

        return is_array($rows) && array_is_list($rows) ? $rows : throw GitHubApiException::unavailable();
    }
}
