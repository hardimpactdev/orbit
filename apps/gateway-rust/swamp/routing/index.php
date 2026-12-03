<?php

declare(strict_types=1);

use App\Http\Middleware\AnnounceDesiredCliVersion;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Symfony\Component\HttpFoundation\Response;

// Isolated entry point. PHP owns the public transport and the complete MCP catalogue.
// Both MCP dispatchers call the same named API routes as HTTP and the CLI.
final class FirewallHandoff
{
    private const ROUTES = ['firewall:allow', 'firewall:deny', 'firewall:remove', 'firewall:list'];

    public function handle(Request $request, Closure $next): Response
    {
        $route = $request->route();
        if (! in_array($route?->getName(), self::ROUTES, true)) {
            return $next($request);
        }

        $peer = (string) $request->server('REMOTE_ADDR');
        if (filter_var($peer, FILTER_VALIDATE_IP) === false) {
            abort(403);
        }
        // Build from Laravel's matched route, including canonical path and original query.
        $path = str_replace('{node}', rawurlencode((string) $route->originalParameter('node')), $route->uri());
        $query = $request->server('QUERY_STRING');
        $url = 'http://127.0.0.1/'.$path.($query === '' || $query === null ? '' : '?'.$query);
        $headers = ['Accept: application/json', 'Content-Type: application/json', 'X-Orbit-Ingress-Peer: '.$peer,
            'X-Orbit-Request-Id: '.$request->attributes->get('orbit.request_id')];
        if ($request->headers->has('Idempotency-Key')) {
            $value = $request->header('Idempotency-Key');
            $headers[] = $value === '' ? 'Idempotency-Key;' : 'Idempotency-Key: '.$value;
        }
        $curl = curl_init($url);
        curl_setopt_array($curl, [CURLOPT_UNIX_SOCKET_PATH => getenv('FIREWALL_SOCKET'),
            CURLOPT_PROXY => '', CURLOPT_CUSTOMREQUEST => $request->method(), CURLOPT_HTTPHEADER => $headers,
            CURLOPT_RETURNTRANSFER => true, CURLOPT_TIMEOUT => 15, CURLOPT_CONNECTTIMEOUT => 1]);
        if ($request->isMethod('POST')) {
            curl_setopt($curl, CURLOPT_POSTFIELDS, $request->getContent());
        }
        $handledBy = null;
        curl_setopt($curl, CURLOPT_HEADERFUNCTION, static function ($handle, string $line) use (&$handledBy): int {
            if (stripos($line, 'x-orbit-spike-handler:') === 0) {
                $handledBy = trim(substr($line, strlen('x-orbit-spike-handler:')));
            }
            return strlen($line);
        });
        $body = curl_exec($curl);
        $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
        if (! is_string($body) || $status === 0) {
            return response()->json(['error' => ['code' => 'firewall.gateway_unavailable']], 503);
        }
        $response = response($body, $status, ['Content-Type' => 'application/json']);
        if ($handledBy === 'rust') {
            // Proof instrumentation. Record only the selected route, actual caller and response status.
            file_put_contents(dirname(getenv('FIREWALL_SOCKET')).'/trace.jsonl', json_encode([$route->getName(), $peer, $status])."\n", FILE_APPEND | LOCK_EX);
            $response->headers->set('X-Orbit-Spike-Handler', 'rust');
        }
        if ($request->headers->has(AnnounceDesiredCliVersion::ClientVersionHeader)) {
            $request->setUserResolver(static fn () => RequireActiveWireGuardPeer::activePeer($request));
            return app(AnnounceDesiredCliVersion::class)->handle($request, static fn () => $response);
        }

        return $response;
    }
}

define('LARAVEL_START', microtime(true));
$root = getenv('GATEWAY_ROOT');
require $root.'/vendor/autoload.php';
$app = require $root.'/bootstrap/app.php';
$kernel = $app->make(Kernel::class);
$kernel->bootstrap();
// An explicit fixture switch restores PHP at the same address. A socket failure alone returns 503.
if (! is_file(dirname(getenv('FIREWALL_SOCKET')).'/use-php')) {
    $kernel->prependMiddlewareToGroup('api', FirewallHandoff::class);
}
$app->handleRequest(Request::capture());
