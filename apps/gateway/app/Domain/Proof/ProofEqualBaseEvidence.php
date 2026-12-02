<?php

declare(strict_types=1);

namespace App\Domain\Proof;

/** Facts captured by the same GitHub reads that authorize and select a proof. */
final class ProofEqualBaseEvidence
{
    public ?string $commitTree = null;

    public ?string $branchHead = null;

    public ?string $identical = null;

    public ?string $proofTree = null;
}
