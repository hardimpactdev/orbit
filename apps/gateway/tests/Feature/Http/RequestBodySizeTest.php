<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Node;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Request;

uses(LazilyRefreshDatabase::class);

it('refuses a declared overflow without inspecting the body and records only an authenticated command', function (string $path, bool $peer, bool $recorded): void {
    if ($peer) {
        $node = Node::withoutEvents(fn () => Node::query()->create([
            'name' => 'peer', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'public_ssh_host' => '192.0.2.1', 'wireguard_ip' => '192.0.2.1',
        ]));
    }
    $request = new class(server: ['REQUEST_METHOD' => 'POST', 'REQUEST_URI' => $path, 'REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json', 'CONTENT_LENGTH' => (string) (ini_parse_quantity(ini_get('post_max_size')) + 1)]) extends Request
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
        ->and(Activity::query()->count())->toBe($recorded ? 1 : 0);
    if ($recorded) {
        $activity = Activity::query()->sole();
        expect($activity->command)->toBe('doctor')
            ->and($activity->status)->toBe('failed')
            ->and($activity->error_code)->toBe('http.413')
            ->and($activity->request_id)->toBe($response->headers->get('X-Orbit-Request-Id'))
            ->and($activity->caller_node_id)->toBe($node->id)
            ->and($activity->properties['input'])->toBe([]);
    }
})->with([
    'command from an active peer' => ['/api/v1/doctor', true, true],
    'unknown peer' => ['/api/v1/doctor', false, false],
    'route excluded from Activity' => ['/api/v1/projects/1/dependency-read-token', true, false],
    'unknown route' => ['/api/v1/no-such-command', true, false],
]);
