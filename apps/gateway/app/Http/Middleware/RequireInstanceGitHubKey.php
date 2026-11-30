<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Instances\InstanceGitHubKey;
use App\Http\Responses\ApiErrorResponse;
use App\Models\InstanceRuntime;
use Closure;
use Illuminate\Http\Request;
use Symfony\Component\HttpFoundation\Response;

/**
 * A development container's call for the public GitHub read token through its Node's forwarder
 * (docs/reference/development-containers.md#github-read-token): the bearer is the container's own GitHub key, and the request comes
 * from the WireGuard address of that container's Node. The Node alone is not enough: every container on it calls from that address.
 */
final class RequireInstanceGitHubKey
{
    public const string Attribute = 'orbit.github_runtime';

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $runtime = InstanceGitHubKey::runtime($request->bearerToken());
        if (! $runtime instanceof InstanceRuntime) {
            return $this->refuse($request, 'github_token.key_invalid', 'A container GitHub key is required.', 401);
        }
        if (RequireActiveWireGuardPeer::activePeer($request)?->id !== $runtime->node_id) {
            return $this->refuse($request, 'github_token.peer_mismatch', 'The key belongs to a container on another Node.', 403);
        }
        $request->attributes->set(self::Attribute, $runtime);

        return $next($request);
    }

    private function refuse(Request $request, string $code, string $message, int $status): Response
    {
        $request->attributes->set('orbit.error_code', $code);

        return ApiErrorResponse::make($request, $code, $message, [], $status);
    }
}
