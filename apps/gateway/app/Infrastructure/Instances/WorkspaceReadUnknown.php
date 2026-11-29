<?php

declare(strict_types=1);

namespace App\Infrastructure\Instances;

use RuntimeException;

/** A composed workspace read that ends `unknown`, with the reason main's reader gives (ContainerWorkspaceRead::Reasons). */
final class WorkspaceReadUnknown extends RuntimeException
{
    public function __construct(public readonly string $reason)
    {
        parent::__construct($reason);
    }
}
