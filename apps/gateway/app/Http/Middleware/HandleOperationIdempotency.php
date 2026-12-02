<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Data\Operations\OperationData;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationRequestFingerprint;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\Task;
use Closure;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Validation\ValidationException;
use Symfony\Component\HttpFoundation\Response;

/** Checks a start key after access checks, before Form Requests or target creation. */
final readonly class HandleOperationIdempotency
{
    public function __construct(private OperationIdempotency $idempotency) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $route = $request->route();

        if (! $route instanceof Route) {
            return $next($request);
        }

        if ($request->routeIs('task:cancel') && $request->route('task') instanceof Task && $request->route('task')->parent_id !== null) {
            return $next($request);
        }

        $start = StartsOperation::forRoute($route);
        if ($start === null || ! $start->keyed) {
            return $next($request);
        }
        $kind = $start->requestKind($request);
        OperationKinds::executor($kind);
        $identity = self::identity($request, $route, $start);
        if ($identity === null) {
            return $next($request);
        }

        return $this->idempotency->under($kind, $identity['key'], $identity['fingerprint'], function () use ($kind, $next, $request): Response {
            $operation = $this->idempotency->replay($kind);

            return $operation === null ? $next($request) : response()->json([
                'data' => (in_array($operation->kind, ['tasks.cancel', 'node.add'], true)
                    ? OperationData::summary($operation, $operation->callerNodeId() === null ? null : Node::query()->find($operation->callerNodeId())?->name)
                    : OperationData::fromModel($operation, $operation->callerNodeId() === null ? null : Node::query()->find($operation->callerNodeId())?->name))->toArray(),
                'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
            ], 202);
        });
    }

    /**
     * The public request determines the identity before either runtime owns admission or replay.
     *
     * @return array{key: string, fingerprint: string}|null
     */
    public static function identity(Request $request, Route $route, StartsOperation $start): ?array
    {
        if (! $request->headers->has('Idempotency-Key')) {
            if ($start->requiresKey) {
                throw ValidationException::withMessages(['Idempotency-Key' => ['Idempotency-Key is required.']]);
            }

            return null;
        }

        $keys = $request->headers->all('Idempotency-Key');
        $key = $keys[0] ?? '';
        if (count($keys) !== 1 || preg_match('/\A[A-Za-z0-9._:-]{1,128}\z/D', $key) !== 1) {
            throw ValidationException::withMessages(['Idempotency-Key' => ['The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.']]);
        }

        $caller = $request->user();

        return [
            'key' => $key,
            'fingerprint' => app(OperationRequestFingerprint::class)->make(
                $caller instanceof Node ? $caller : null, $route->getName(), $route->parameters(), $request->getContent(), $start,
            ),
        ];
    }
}
