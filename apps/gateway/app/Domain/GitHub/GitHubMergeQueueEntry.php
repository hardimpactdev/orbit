<?php

declare(strict_types=1);

namespace App\Domain\GitHub;

/**
 * One active entry for a pull request in GitHub's merge queue.
 */
final readonly class GitHubMergeQueueEntry
{
    public function __construct(
        public string $state,
        public ?string $headCommitOid = null,
        public ?int $position = null,
        public ?string $entryId = null,
    ) {}
}
