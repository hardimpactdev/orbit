<?php

declare(strict_types=1);

namespace App\Actions\Fleet;

use App\Domain\Fleet\FleetRolloutAlerts;
use App\Domain\Fleet\RecipeMaintenanceAlerts;
use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\RepositoryPullRequestAccess;
use App\Domain\GitHub\RequiredCheckState;
use App\Infrastructure\MachineSoftware\RecipeArtifactsBump;
use App\Infrastructure\MachineSoftware\RecipeLoader;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Http;
use Throwable;
use UnexpectedValueException;

/** Merge only the App's verified snapshot or authenticated artifact update on green. */
final readonly class MergeNightlyRecipePullRequestsAction
{
    public function __construct(
        private RepositoryPullRequestAccess $access,
        private GitHubApi $github,
        private GitHubAppStore $store,
        private RecipeMaintenanceAlerts $alerts,
        private NightlyRecipeContents $contents,
        private RecipeArtifactsBump $artifacts,
        private RecipeLoader $loader,
    ) {}

    public function execute(): void
    {
        $credentials = $this->store->credentials();
        $repository = GitHubRepository::fromOrigin('https://github.com/'.FleetRolloutAlerts::repository());
        if ($credentials === null || $repository === null) {
            return;
        }
        try {
            $token = $this->access->token($repository);
            $pulls = $this->github->openPullRequests($token, $repository);
        } catch (Throwable) {
            $this->blocked('list', 'Nightly recipe PRs could not be read. No automatic merge was attempted.');

            return;
        }
        foreach ($pulls as $pull) {
            $artifactUpdate = preg_match('/\Anightly\/artifacts-[0-9a-f]{12}\z/', $pull->headRef) === 1;
            if (! $artifactUpdate && preg_match('/\Anightly\/recipe-[0-9]{8}\z/', $pull->headRef) !== 1) {
                continue;
            }
            try {
                $http = Http::baseUrl('https://api.github.com/repos/'.$repository->owner.'/'.$repository->name)
                    ->withToken($token)->acceptJson()->timeout(15)->connectTimeout(5);
                $path = '/pulls/'.$pull->number;
                $author = $credentials->slug.'[bot]';
                $this->metadata($http->get($path)->throw()->json(), $pull->headSha, $pull->headRef, $repository, $author, $artifactUpdate);
                $checksToken = $this->access->checksToken($repository);
                $check = config()->string('orbit.gateway_releases.check');
                $green = $checksToken !== null && RequiredCheckState::of($this->github->checkRuns($checksToken, $repository, $pull->headSha, $check), $pull->headSha, $check) === RequiredCheckState::Passed;
                if (! $artifactUpdate && ! $green) {
                    continue;
                }
                // Authenticate artifact PRs before the green gate so superseded builds can close even on red checks.
                $commits = $http->get($path.'/commits', ['per_page' => 2])->throw()->json();
                $files = $http->get($path.'/files', ['per_page' => 2])->throw()->json();
                $this->require($this->contents->appCommit($commits, $pull->headSha, $author),
                    'Expected exactly one Gateway App commit with a verified GitHub web-flow signature.');
                $parents = data_get($commits, '0.parents');
                $parent = data_get($commits, '0.parents.0.sha');
                if (! is_array($parents) || count($parents) !== 1 || ! $this->contents->isSha($parent)) {
                    throw new UnexpectedValueException('Expected a single-parent snapshot commit.');
                }
                if ($artifactUpdate) {
                    $current = $this->artifactPatch($http, $files, $parent, $pull->headSha, $pull->headRef);
                    if ($current === null) {
                        continue;
                    }
                    if (! $current) {
                        $this->metadata($http->get($path)->throw()->json(), $pull->headSha, $pull->headRef, $repository, $author, true);
                        $http->patch($path, ['state' => 'closed'])->throw();

                        continue;
                    }
                    if (! $green) {
                        continue;
                    }
                } else {
                    $this->patch($http, $files, $parent, $pull->headSha, substr($pull->headRef, -8).'T000000Z');
                }
                $this->metadata($http->get($path)->throw()->json(), $pull->headSha, $pull->headRef, $repository, $author, $artifactUpdate);
                $merged = $this->github->mergePullRequest($token, $repository, $pull->number, $pull->headSha);
                $this->require($merged->merged, 'GitHub refused the expected-head merge; recheck the PR and branch protection.');
            } catch (Throwable $error) {
                $reason = $error instanceof UnexpectedValueException ? $error->getMessage() : 'GitHub evidence could not be verified.';
                $this->blocked($pull->number.':'.$pull->headSha, "Nightly recipe PR [{$pull->url}] blocked: {$reason}");
            }
        }
    }

    private function metadata(mixed $pr, string $sha, string $branch, GitHubRepository $repository, string $author, bool $artifactUpdate): void
    {
        $name = $repository->owner.'/'.$repository->name;
        $this->require(data_get($pr, 'state') === 'open' && data_get($pr, 'draft') === false
            && data_get($pr, 'base.ref') === 'main' && data_get($pr, 'base.repo.full_name') === $name
            && data_get($pr, 'head.ref') === $branch && data_get($pr, 'head.repo.full_name') === $name && data_get($pr, 'head.sha') === $sha,
            'The open PR target or head changed.');
        $this->require(data_get($pr, 'user.login') === $author && data_get($pr, 'user.type') === 'Bot', 'The PR author is not the Gateway App.');
        $this->require(data_get($pr, 'commits') === 1, 'Extra commits block automatic merge.');
        $this->require(data_get($pr, 'changed_files') === 1 && ($artifactUpdate || (data_get($pr, 'additions') === 1 && data_get($pr, 'deletions') === 1)),
            'Only one snapshot line may change.');
    }

    private function artifactPatch(PendingRequest $http, mixed $files, string $parent, string $head, string $branch): ?bool
    {
        $this->require(is_array($files) && array_is_list($files) && count($files) === 1
            && data_get($files, '0.filename') === OpenNightlyRecipePullRequestAction::Path && data_get($files, '0.status') === 'modified',
            'Artifact updates may change only the recipe.');
        $before = $this->contents->read($http, $parent);
        $after = $this->contents->read($http, $head);
        $this->loader->decode($before);
        $this->loader->decode($after);
        $this->artifacts->validateChange($before, $after);
        $this->require($branch === OpenRecipeArtifactsPullRequestAction::BranchPrefix.$this->artifacts->fingerprint($after), 'The artifact branch does not name its pins.');
        $key = 'machine-recipe:artifact-proof:'.hash('sha256', $parent.$head.$before.$after);
        $latest = Cache::get($key);
        if (! is_string($latest)) {
            // Failures cool down too; network outages and incomplete builds must not rerun each minute.
            if (! Cache::add($key.':attempt', true, 3600)) {
                return null;
            }
            $latest = $this->artifacts->indexes($before);
            $this->loader->decode($latest);
            if ($latest !== $before) {
                $this->artifacts->validateChange($before, $latest);
            }
            Cache::put($key, $latest, 3600);
        }

        return $latest === $after;
    }

    private function patch(PendingRequest $http, mixed $files, string $parent, string $head, string $snapshot): void
    {
        $this->require(is_array($files) && array_is_list($files) && count($files) === 1
            && data_get($files, '0.filename') === OpenNightlyRecipePullRequestAction::Path && data_get($files, '0.status') === 'modified'
            && data_get($files, '0.additions') === 1 && data_get($files, '0.deletions') === 1 && data_get($files, '0.changes') === 2,
            'The PR files are not exactly the recipe snapshot change.');
        $patch = data_get($files, '0.patch');
        if (! is_string($patch)) {
            throw new UnexpectedValueException('GitHub omitted the recipe patch.');
        }
        $removed = $added = [];
        foreach (explode("\n", $patch) as $line) {
            if (str_starts_with($line, '-')) {
                $removed[] = substr($line, 1);
            } elseif (str_starts_with($line, '+')) {
                $added[] = substr($line, 1);
            }
        }
        if (count($removed) !== 1 || count($added) !== 1) {
            throw new UnexpectedValueException('The recipe patch changes more than one line.');
        }
        $before = $this->contents->read($http, $parent);
        $after = $this->contents->read($http, $head);
        $old = $this->contents->snapshot($before);
        $this->require($snapshot > $old && $this->contents->snapshot($after) === $snapshot
            && preg_match('/\A\s*"snapshot"\s*:\s*"'.preg_quote($old, '/').'"\s*,?\z/', $removed[0]) === 1
            && $added[0] === str_replace($old, $snapshot, $removed[0]), 'The patch does not advance only ubuntu.snapshot to its branch date.');
        $expected = str_replace($removed[0], $added[0], $before, $count);
        $this->require($count === 1 && $after === $expected, 'Recipe contents include changes outside the snapshot line.');
    }

    private function require(bool $condition, string $reason): void
    {
        if (! $condition) {
            throw new UnexpectedValueException($reason);
        }
    }

    private function blocked(string $key, string $summary): void
    {
        if (Cache::add('machine-recipe:blocked-pr:'.$key, true, 86400)) {
            $this->alerts->halted($summary);
        }
    }
}
