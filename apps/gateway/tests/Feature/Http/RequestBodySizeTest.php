<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Node;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

it('refuses an overflow without inspecting the body and records only an audited command from an active peer', function (string $path, bool $peer, ?string $command, bool $chunked = false): void {
    config(['orbit.rust_families' => 'database', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake();
    if ($peer) {
        $node = Node::withoutEvents(fn () => Node::query()->create([
            'name' => 'peer', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'public_ssh_host' => '192.0.2.1', 'wireguard_ip' => '192.0.2.1',
        ]));
    }
    $size = $chunked ? ['ORBIT_BODY_TOO_LARGE' => '1'] : ['CONTENT_LENGTH' => (string) (ini_parse_quantity((string) ini_get('post_max_size')) + 1)];
    $request = new class(server: ['REQUEST_METHOD' => 'POST', 'REQUEST_URI' => $path, 'REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json', ...$size]) extends Request
    {
        public function getContent(bool $asResource = false): never
        {
            throw new LogicException('Reading the oversized body would also allow Laravel to decode it.');
        }
    };
    $response = app(Kernel::class)->handle($request);
    expect($response->getStatusCode())->toBe(413)
        ->and(json_decode($response->getContent())->error->code)->toBe('http.413')
        ->and(json_decode($response->getContent())->error->details)->toBeInstanceOf(stdClass::class)
        ->and(Activity::query()->count())->toBe($command === null ? 0 : 1);
    Http::assertNothingSent();
    if ($command !== null) {
        $activity = Activity::query()->sole();
        expect($activity->command)->toBe($command)
            ->and($activity->status)->toBe('failed')
            ->and($activity->error_code)->toBe('http.413')
            ->and($activity->request_id)->toBe($response->headers->get('X-Orbit-Request-Id'))
            ->and($activity->caller_node_id)->toBe($node->id)
            ->and($activity->properties['input'])->toBe([]);
    }
})->with([
    'PHP command from an active peer' => ['/api/v1/doctor', true, 'doctor'],
    'Rust command with a declared overflow' => ['/api/v1/database-connections/sample/query', true, 'database:query'],
    'Rust command with a chunked overflow' => ['/api/v1/database-connections/sample/query', true, 'database:query', true],
    'unknown peer' => ['/api/v1/doctor', false, null],
    'route excluded from Activity' => ['/api/v1/projects/1/dependency-read-token', true, null],
    'unknown route' => ['/api/v1/no-such-command', true, null],
]);
