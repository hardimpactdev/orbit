<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Models\Node;

/** Publish the Gateway's recorded public pins through the shared native intent. */
interface WorkerKnownHostsPublisher
{
    public function publish(?Node $changed = null): void;
}
