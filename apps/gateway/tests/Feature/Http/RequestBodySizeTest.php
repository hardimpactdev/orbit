<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Projects\ProjectType;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Project;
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
function sendOversized(string $path, string $overflow, string $method = 'POST'): Response|Symfony\Component\HttpFoundation\Response
{
    $server = ['REQUEST_METHOD' => $method, 'REQUEST_URI' => $path, 'REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json'];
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

/** Sends the same command with a small body, as a normal request. */
function sendNormal(string $path, string $method = 'POST'): Symfony\Component\HttpFoundation\Response
{
    return app(Kernel::class)->handle(Request::create($path, $method, server: ['REMOTE_ADDR' => '192.0.2.1', 'CONTENT_TYPE' => 'application/json'], content: '{}'));
}

/** @return array<string, mixed> the outcome and attribution of the newest Activity */
function newestAttribution(): array
{
    return Activity::query()->latest('id')->firstOrFail()->only(['command', 'error_code', 'subject_type', 'subject_id', 'target_node_id']);
}

it('attributes an oversized command to the subject and target Node the path names, as a normal request does', function (string $overflow, string $method, string $path): void {
    $node = bodySizePeer('active', grant: false);
    $project = Project::query()->create(['name' => 'app', 'slug' => 'app', 'code' => 'APP', 'type' => ProjectType::NodePackage,
        'repository_url' => 'https://github.com/nckrtl/app.git', 'default_branch' => 'main']);
    $path = strtr($path, ['{node}' => $node->id, '{project}' => $project->id]);

    sendNormal($path, $method);
    $normal = newestAttribution();
    sendOversized($path, $overflow, $method);

    expect(Activity::query()->count())->toBe(2)
        ->and(newestAttribution())->toBe($normal)
        ->and($normal['subject_id'])->toBe(str_contains($path, 'projects') ? $project->id : $node->id)
        ->and($normal['target_node_id'])->toBe(str_contains($path, 'projects') ? null : $node->id);
})->with(['declared', 'streamed'])->with([
    // The access check denies the bound Node.
    'firewall:allow denied' => ['POST', '/api/v1/nodes/{node}/firewall-rules/allow'],
    // A scoped binding fails on the child after binding the parent Project.
    'scoped binding 404' => ['PUT', '/api/v1/projects/{project}/process-definitions/999'],
]);

it('records nothing when a body field could change the access decision', function (string $overflow, string $path): void {
    $node = bodySizePeer('active', grant: true);
    $gateway = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'public_ssh_host' => '192.0.2.3', 'wireguard_ip' => '192.0.2.3',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $project = Project::query()->create(['name' => 'app', 'slug' => 'app', 'code' => 'APP', 'type' => ProjectType::NodePackage,
        'repository_url' => 'https://github.com/nckrtl/app.git', 'default_branch' => 'main']);
    $instance = Instance::withoutEvents(fn () => Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/home/orbit/apps/app/default']));

    sendOversized(strtr($path, ['{instance}' => $instance->id]), $overflow);

    expect(Activity::query()->count())->toBe(0);
})->with(['declared', 'streamed'])->with([
    // A `parent_id` on the peer's own Instance admits a child task that the Gateway check alone denies.
    'task child create' => ['/api/v1/tasks'],
    // A destination `node_id` adds a Node the caller may lack, after the source passes.
    'instance:transfer source only' => ['/api/v1/instances/{instance}/transfer'],
]);
