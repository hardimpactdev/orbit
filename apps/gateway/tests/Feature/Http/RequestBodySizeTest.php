<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeAccess;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Log;

uses(LazilyRefreshDatabase::class);

/** @param array<string, string> $server */
function oversizedRequest(string $overflow, string $path, array $server = []): Request
{
    $server += ['REQUEST_METHOD' => 'POST', 'REQUEST_URI' => $path, 'REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json'];
    // Declared by Content-Length, or streamed past Caddy's limit and flagged by Caddy.
    $server += $overflow === 'declared'
        ? ['CONTENT_LENGTH' => (string) (ini_parse_quantity(ini_get('post_max_size')) + 1)]
        : ['CONTENT_LENGTH' => '', 'ORBIT_BODY_TOO_LARGE' => '1'];

    return new class(server: $server) extends Request
    {
        public function getContent(bool $asResource = false): never
        {
            throw new LogicException('Reading the oversized body would also allow Laravel to decode it.');
        }
    };
}

it('refuses an oversized command without reading the body and records no Activity', function (string $overflow, string $path, ?string $status, bool $grant): void {
    if ($status !== null) {
        $node = Node::withoutEvents(fn () => Node::query()->create([
            'name' => 'peer', 'status' => $status, 'platform' => 'linux', 'user' => 'orbit',
            'public_ssh_host' => '192.0.2.1', 'wireguard_ip' => '192.0.2.1',
        ]));
        if ($grant) {
            NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $node->id]);
        }
    }
    Log::spy();
    $request = oversizedRequest($overflow, $path);

    $response = app(Kernel::class)->handle($request);

    expect($response->getStatusCode())->toBe(413)
        ->and(json_decode($response->getContent())->error->code)->toBe('http.413')
        ->and(json_decode($response->getContent())->error->details)->toBeInstanceOf(stdClass::class)
        ->and($response->headers->get('X-Orbit-Request-Id'))->not->toBeEmpty()
        ->and(Activity::query()->count())->toBe(0);
    $requestId = $response->headers->get('X-Orbit-Request-Id');
    Log::shouldHaveReceived('warning')->once()->withArgs(fn (string $message, array $context): bool => $context['request_id'] === $requestId
        && $context['method'] === 'POST' && $context['path'] === $path && $context['peer'] === '192.0.2.1'
        && $context['refused_by'] === $overflow && ($context['declared_length'] === null) === ($overflow === 'streamed'));
})->with(['declared', 'streamed'])->with([
    'active peer with a grant' => ['/api/v1/doctor', 'active', true],
    'active peer without a grant' => ['/api/v1/doctor', 'active', false],
    'inactive peer' => ['/api/v1/doctor', 'failed', true],
    'unknown peer' => ['/api/v1/doctor', null, false],
    'route excluded from Activity' => ['/api/v1/projects/1/dependency-read-token', 'active', true],
    'unknown route' => ['/api/v1/no-such-command', 'active', true],
]);

it('refuses an oversized browser request from a disallowed origin with 413, not 403', function (string $overflow): void {
    $request = oversizedRequest($overflow, '/api/v1/doctor', ['HTTP_ORIGIN' => 'https://evil.example', 'HTTP_SEC_FETCH_SITE' => 'cross-site']);

    $response = app(Kernel::class)->handle($request);

    expect($response->getStatusCode())->toBe(413)
        ->and(json_decode($response->getContent())->error->code)->toBe('http.413');
})->with(['declared', 'streamed']);

it('still refuses a normal browser request from a disallowed origin', function (): void {
    $response = $this->withHeaders(['Origin' => 'https://evil.example', 'Sec-Fetch-Site' => 'cross-site'])
        ->postJson('/api/v1/doctor', []);

    $response->assertStatus(403)->assertJsonPath('error.code', 'api.origin_refused');
});
