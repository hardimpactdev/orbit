<?php

declare(strict_types=1);

namespace App\Infrastructure\Caddy\Build;

use App\Models\Node;
use Illuminate\Container\Attributes\Tag;

/** The qualified extension sites consumed by both whole-Node renderers. */
final readonly class CaddyContributions
{
    /** @param iterable<ContributedCaddySiteSource> $sources */
    public function __construct(#[Tag(ContributedCaddySiteSource::class)] private iterable $sources) {}

    /** @return list<ContributedCaddySiteSource> */
    public function sources(): array
    {
        $sorted = [];
        foreach ($this->sources as $source) {
            $sorted[] = $source;
        }
        usort($sorted, static fn (ContributedCaddySiteSource $a, ContributedCaddySiteSource $b): int => $a->order() <=> $b->order());

        return $sorted;
    }

    /** @return list<CaddySite> */
    public function sites(Node $node): array
    {
        $sites = [];
        foreach ($this->sources() as $source) {
            array_push($sites, ...$source->sites($node));
        }

        return $sites;
    }
}
