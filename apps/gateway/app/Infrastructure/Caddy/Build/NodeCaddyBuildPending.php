<?php

declare(strict_types=1);

namespace App\Infrastructure\Caddy\Build;

use App\Domain\Shared\ResourceOperationException;

/**
 * A Node Caddy publication still running when the build stopped waiting. Unlike its parent it may still change the
 * Node: the Operation runs on, and a caller that maps build failures keeps its own code unless it handles this one.
 */
final class NodeCaddyBuildPending extends NodeCaddyBuildException
{
    public function __construct(string $nodeName, public readonly int $operationId)
    {
        parent::__construct($nodeName, 'publish', "Caddy publication Operation [{$operationId}] is still running.");
    }

    /** The pending answer of a caller that has no code of its own: the publication runs on and publishes when it ends. */
    public function pending(): ResourceOperationException
    {
        return new ResourceOperationException('caddy.publication_pending', $this->getMessage(), 409, $this, ['operation_id' => $this->operationId]);
    }
}
