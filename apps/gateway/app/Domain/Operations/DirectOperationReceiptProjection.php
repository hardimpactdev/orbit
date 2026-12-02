<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Models\Operation;

/** Projects the bound Rust worker's durable receipt, including any private output. */
interface DirectOperationReceiptProjection
{
    public function applyReceipt(Operation $operation): void;
}
