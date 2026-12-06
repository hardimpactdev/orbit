<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Nodes\NodeAgentPendingKey;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use Closure;
use Illuminate\Http\Request;
use Symfony\Component\HttpFoundation\Response;

/**
 * Requires the Node agent's secret on every agent endpoint, after RequireActiveWireGuardPeer has named
 * the Node (ADR 0155). Every Unix user on a Node shares its WireGuard address; only the agent can read
 * the secret.
 */
final class RequireNodeAgentSecret
{
    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $node = $request->user();

        if (! $node instanceof Node) {
            throw new ResourceOperationException('peer.identity_unknown', 'Active WireGuard peer identity required.', 403);
        }

        $this->authenticate($node, $request->bearerToken());

        return $next($request);
    }

    private function authenticate(Node $node, ?string $secret): void
    {
        if (! is_string($secret) || $secret === '') {
            throw new ResourceOperationException('agent.secret_required', 'The Node agent secret is required.', 401);
        }

        $given = hash('sha256', $secret);
        $current = self::matches($node->agent_secret_hash, $given);
        // A rekey's pending key is accepted beside the current one; its first login makes it the only key.
        $pending = self::matches($node->agent_secret_pending_hash, $given);
        if ($pending) {
            NodeAgentPendingKey::promoteOnLogin($node);
        }
        if (! $current && ! $pending) {
            throw new ResourceOperationException('agent.secret_invalid', 'The Node agent secret is not valid.', 403);
        }
    }

    private static function matches(?string $stored, string $given): bool
    {
        return is_string($stored) && preg_match('/\\A[0-9a-f]{64}\\z/D', $stored) === 1 && hash_equals($stored, $given);
    }
}
