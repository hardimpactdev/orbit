<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubReview;

/**
 * What `proof:run` reads from the Orbit repository on GitHub through the Gateway's App. It fetches no code.
 *
 * @throws GitHubApiException when GitHub, the App or its installation cannot answer
 */
interface ProofCommitSource
{
    public function commitExists(string $sha): bool;

    /** @return list<string> the branches of the repository whose head is exactly this commit */
    public function branchesWithHead(string $sha): array;

    /** @return list<ProofPullRequest> the pull requests that have this commit as their head, in any state */
    public function pullRequestsWithHead(string $sha): array;

    /** Whether the user has write access to the repository. */
    public function canWrite(string $login): bool;

    /** @return list<GitHubReview> */
    public function reviews(int $pullRequest): array;

    /** The diff of the commit against its merge base with the base branch. */
    public function changes(string $sha): ProofChangedFiles;

    /** How `$to` stands to `$from` and the files that differ between them; null when GitHub knows neither of them or one of them. */
    public function range(string $from, string $to): ?ProofCommitRange;

    /**
     * The diff of every intervening non-merge commit against its parent; base exclusive, head inclusive.
     * A merge brings in another line's changes, such as a sync with the target branch, so it is left out.
     * Null means the base is missing or is not an ancestor. An incomplete history throws.
     *
     * @param  list<string>  $present  paths in the final diff to check even if GitHub caps a commit’s file list
     * @return array<string,ProofChangedFiles>|null
     */
    public function history(string $base, string $head, array $present = []): ?array;

    /** The text of one file at the commit, or null when the commit has no such file. */
    public function file(string $sha, string $path): ?string;

    /** @return array<string,mixed>|null runner selection artifact for exactly this comparison; null means run whole files */
    public function caseSelection(string $base, string $head): ?array;

    /** @return list<string> every file path of the commit's `swamp/proof` tree */
    public function proofPaths(string $sha): array;
}
