<?php

declare(strict_types=1);

namespace App\Infrastructure\Instances;

use RuntimeException;

/**
 * A composed workspace read that ends `unknown`, with the reason main's reader gives (ContainerWorkspaceRead::Reasons), and the
 * executor's failure code when a read failed with one.
 */
final class WorkspaceReadUnknown extends RuntimeException
{
    public function __construct(public readonly string $reason, public readonly ?string $failure = null)
    {
        parent::__construct($reason);
    }
}
