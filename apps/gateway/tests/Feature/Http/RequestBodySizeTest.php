<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeAccess;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Request;
use Illuminate\Http\Response;

uses(LazilyRefreshDatabase::class);

/** A peer Node at 192.0.2.1, with an access grant to itself when $grant is set. */
function bodySizePeer(string $status, bool $grant): Node
{
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'peer', 'status' => $status, 'platform' => 'linux', 'user' => 'orbit',
        'public_ssh_host' => '192.0.2.1', 'wireguard_ip' => '192.0.2.1',
    ]));
    if ($grant) {
        NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $node->id]);
    }

    return $node;
}

/** Sends an oversized POST whose body must stay unread: declared by Content-Length, or streamed past Caddy's limit. */
function sendOversized(string $path, string $overflow): Response|Symfony\Component\HttpFoundation\Response
{
    $server = ['REQUEST_METHOD' => 'POST', 'REQUEST_URI' => $path, 'REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json'];
    $server += $overflow === 'declared'
        ? ['CONTENT_LENGTH' => (string) (ini_parse_quantity(ini_get('post_max_size')) + 1)]
        : ['CONTENT_LENGTH' => '', 'ORBIT_BODY_TOO_LARGE' => '1'];
    $request = new class(server: $server) extends Request
    {
        public function getContent(bool $asResource = false): never
        {
            throw new LogicException('Reading the oversized body would also allow Laravel to decode it.');
        }
    };

    $response = app(Kernel::class)->handle($request);
    expect($response->getStatusCode())->toBe(413)
        ->and(json_decode($response->getContent())->error->code)->toBe('http.413')
        ->and(json_decode($response->getContent())->error->details)->toBeInstanceOf(stdClass::class);

    return $response;
}

it('records an oversized command only for a caller that passes the route access check', function (string $overflow, string $path, ?string $status, bool $grant, ?string $recorded): void {
    $node = $status === null ? null : bodySizePeer($status, $grant);
    $response = sendOversized($path, $overflow);

    expect(Activity::query()->count())->toBe($recorded === null ? 0 : 1);
    if ($recorded !== null) {
        $activity = Activity::query()->sole();
        expect($activity->status)->toBe('failed')
            ->and($activity->error_code)->toBe($recorded)
            ->and($activity->request_id)->toBe($response->headers->get('X-Orbit-Request-Id'))
            ->and($activity->caller_node_id)->toBe($node?->id)
            ->and($activity->properties['input'])->toBe([]);
    }
})->with(['declared', 'streamed'])->with([
    'granted peer' => ['/api/v1/doctor', 'active', true, 'http.413'],
    'active peer without a grant' => ['/api/v1/doctor', 'active', false, 'node_access.required'],
    'inactive peer' => ['/api/v1/doctor', 'failed', true, null],
    'unknown peer' => ['/api/v1/doctor', null, false, null],
    'route excluded from Activity' => ['/api/v1/projects/1/dependency-read-token', 'active', true, null],
    'unknown route' => ['/api/v1/no-such-command', 'active', true, null],
]);

it('applies the node access and bindings the route path names to an oversized command', function (string $overflow): void {
    $node = bodySizePeer('active', grant: false);
    $other = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'other', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '192.0.2.2',
    ]));
    NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $other->id]);

    sendOversized("/api/v1/nodes/{$node->id}/firewall-rules/allow", $overflow);
    sendOversized("/api/v1/nodes/{$other->id}/firewall-rules/allow", $overflow);
    sendOversized('/api/v1/nodes/999/firewall-rules/allow', $overflow);

    expect(Activity::query()->orderBy('id')->get(['command', 'caller_node_id', 'error_code'])->toArray())->toBe([
        ['command' => 'firewall:allow', 'caller_node_id' => $node->id, 'error_code' => 'node_access.required'],
        ['command' => 'firewall:allow', 'caller_node_id' => $node->id, 'error_code' => 'http.413'],
        // Route binding fails before the access check, as on a normal request.
        ['command' => 'firewall:allow', 'caller_node_id' => $node->id, 'error_code' => 'http.404'],
    ]);
})->with(['declared', 'streamed']);
