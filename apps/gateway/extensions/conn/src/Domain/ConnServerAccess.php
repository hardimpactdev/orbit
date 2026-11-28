<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use Illuminate\Database\Eloquent\Builder;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

/**
 * A T3 server belongs to the Node that registered it, or that hosts its Instance. That Node reaches it while it has any node access,
 * and any other caller through node access to that Node ([Access](/reference/conn#access)). A server whose Node was removed needs
 * Gateway access.
 */
final readonly class ConnServerAccess
{
    public function __construct(private NodeAccessAuthorizer $access) {}

    /**
     * @param  Builder<ConnEnvironment>  $query
     * @return Builder<ConnEnvironment>
     */
    public function visible(Node $caller, Builder $query): Builder
    {
        if ($this->access->hasGatewayAuthority($caller)) {
            return $query;
        }
        $reachable = $this->access->accessibleNodeIds($caller);

        // With no edge left the caller has no access at all, so its own servers go too.
        return $query->whereIn('node_id', $reachable === [] ? [] : [$caller->id, ...$reachable]);
    }

    public function allows(Node $caller, ConnEnvironment $environment): bool
    {
        if ($environment->node_id === $caller->id) {
            return $this->access->hasAnyAccess($caller);
        }
        $node = $environment->node;

        return $node instanceof Node ? $this->access->allows($caller, $node) : $this->access->hasGatewayAuthority($caller);
    }

    public function assert(Node $caller, ConnEnvironment $environment): void
    {
        $node = $environment->node;

        if (! $this->allows($caller, $environment)) {
            throw new ResourceOperationException('node_access.required', 'Node access is required.', 403, details: [
                'consumer_node' => ['id' => $caller->id, 'name' => $caller->name],
                'serving_node' => $node instanceof Node ? ['id' => $node->id, 'name' => $node->name] : null,
            ]);
        }
    }
}
