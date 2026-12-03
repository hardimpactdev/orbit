<?php

declare(strict_types=1);

namespace App\Http\Mcp;

use Illuminate\Contracts\Foundation\Application;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Facade;

/**
 * Runs one API operation as an internal request on behalf of the MCP caller.
 *
 * The internal request carries the caller's own REMOTE_ADDR and travels through the HTTP kernel, so the
 * active WireGuard peer check, directed node access, validation, redaction, request correlation, and
 * command activity all apply exactly as they do to the same call made over HTTP by the CLI.
 */
final readonly class ApiDispatcher
{
    public function __construct(private Application $app, private Kernel $kernel) {}

    /** @param array<string, mixed> $arguments */
    public function dispatch(ToolDefinition $definition, array $arguments, Request $caller): ApiResult
    {
        $arguments = $this->argumentsKeepingObjects($definition, $arguments, $caller->getContent());
        $path = $definition->path;
        $query = [];
        $headers = [];

        foreach ($definition->pathInputs as $input) {
            $value = $arguments[$input] ?? null;
            $path = str_replace('{'.$input.'}', rawurlencode(is_scalar($value) ? (string) $value : ''), $path);
            unset($arguments[$input]);
        }

        foreach ($definition->queryInputs as $input) {
            if (array_key_exists($input, $arguments)) {
                $query[$input] = $arguments[$input];
                unset($arguments[$input]);
            }
        }

        foreach ($definition->headerInputs as $input) {
            if (array_key_exists($input, $arguments)) {
                $headers[$input] = is_scalar($arguments[$input]) ? (string) $arguments[$input] : '';
                unset($arguments[$input]);
            }
        }

        $sendsBody = $arguments !== [] || (! $definition->bodyless && ! in_array($definition->method, ['GET', 'DELETE'], true));
        $uri = $query === [] ? $path : $path.'?'.http_build_query($query);

        $request = Request::create(
            uri: $uri,
            method: $definition->method,
            server: [
                'REMOTE_ADDR' => $caller->server('REMOTE_ADDR'),
                'HTTP_ACCEPT' => 'application/json',
                'HTTP_HOST' => $caller->getHttpHost(),
                'HTTPS' => $caller->isSecure() ? 'on' : 'off',
                'CONTENT_TYPE' => 'application/json',
                'HTTP_X_ORBIT_CLIENT' => 'mcp',
            ],
            // Null content makes Symfony read php://input, which under PHP-FPM is the caller's JSON-RPC body.
            content: $sendsBody ? json_encode((object) $arguments, JSON_THROW_ON_ERROR) : '',
        );
        if (! $sendsBody) {
            // Request::create also supplies a form content type for an untyped DELETE.
            $request->headers->remove('Content-Type');
            $request->server->remove('CONTENT_TYPE');
        }
        $request->headers->add($headers);

        try {
            $response = $this->kernel->handle($request);

            return new ApiResult($response->getStatusCode(), (string) $response->getContent());
        } finally {
            // The kernel rebinds the container's request; the MCP transport still answers the caller's.
            $this->app->instance('request', $caller);
            Facade::clearResolvedInstance('request');
        }
    }

    /**
     * Laravel MCP decodes the JSON-RPC body associatively, which turns `{}` into a list.
     * The caller's raw `params.arguments` still has the objects, so the API body keeps them.
     *
     * @param  array<string, mixed>  $arguments
     * @return array<string, mixed>
     */
    private function argumentsKeepingObjects(ToolDefinition $definition, array $arguments, string $raw): array
    {
        $decoded = JsonObjects::decode($raw);
        $params = is_array($decoded) ? ($decoded['params'] ?? null) : null;

        if (! is_array($params) || ($params['name'] ?? null) !== $definition->name || ! is_array($params['arguments'] ?? null) || array_is_list($params['arguments'])) {
            return $arguments;
        }

        $preserved = [];

        foreach ($params['arguments'] as $key => $value) {
            if (is_string($key)) {
                $preserved[$key] = $value;
            }
        }

        return $preserved;
    }
}
