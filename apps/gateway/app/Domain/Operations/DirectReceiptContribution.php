<?php

declare(strict_types=1);

namespace App\Domain\Operations;

/**
 * Kinds an installed extension runs only as a Rust receipt plan, with no Swamp workflow: each names the projection that settles
 * its executor receipt (RustReceiptSettlement). Such a kind declares no direct-start workflow, so no Swamp run can start for it.
 */
interface DirectReceiptContribution
{
    /** @return array<string, string> each kind and its DirectOperationReceiptProjection class; DirectOperation checks both */
    public function receiptProjections(): array;
}
