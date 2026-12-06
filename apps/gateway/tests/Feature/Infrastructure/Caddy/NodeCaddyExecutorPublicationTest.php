<?php

declare(strict_types=1);

use App\Domain\AppDev\RuntimeConvergenceException;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Nodes\NodeRoleOperationException;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\RoutePublicationSites;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\RemoteAppDevCaddyManager;
use App\Infrastructure\AppProd\RemoteAppProdCaddyManager;
use App\Infrastructure\Caddy\Build\NodeCaddyBuilder;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildException;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildPending;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildResult;
use App\Infrastructure\Caddy\Build\NodeCaddyBuilds;
use App\Infrastructure\Nodes\Roles\CaddyRoleFailure;
use App\Infrastructure\WebSocket\NativeWebSocketPublicationManager;
use App\Infrastructure\WebSocket\NativeWebSocketRoutePublisher;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Sleep;
use Orbit\Extensions\AiRouter\Actions\EnableAiRouterAction;
use Orbit\Extensions\AiRouter\Actions\ShowAiRouterStatusAction;
use Orbit\Extensions\AiRouter\Data\EnableAiRouterData;
use Orbit\Extensions\AiRouter\Domain\AiRouterCache;
use Orbit\Extensions\AiRouter\Domain\AiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterPublicationManager;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    config([
        'orbit.rust_families' => 'route',
        'orbit.rust_socket' => '/test/rust.sock',
        'orbit.rust_engine_socket' => '/test/engine.sock',
    ]);
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'edge', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.7', 'architecture' => 'x86_64',
        'public_ssh_host' => '10.44.0.7', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    // The Rust `route.caddy_converge` admission answers this Operation; a test sets its end.
    $this->publication = function (?OperationStatus $status, ?string $code = null, int $http = 202): ?Operation {
        $operation = $status === null ? null : Operation::query()->create(['kind' => 'route.caddy_converge', 'target_type' => 'node_route_projection',
            'target_id' => $this->node->id, 'node_id' => $this->node->id, 'status' => $status, 'error_code' => $code,
            'result' => $status === OperationStatus::Succeeded ? ['ready' => true, 'result' => 'published'] : null,
            'input' => ['reason' => 'Manual Caddy build'], 'state' => []]);
        Http::fake(['*/internal/caddy-build' => $http === 202
            ? Http::response(['operation_id' => $operation?->id], 202)
            : Http::response(['error' => ['code' => 'route.executor_unavailable']], $http)]);

        return $operation;
    };
});

it('publishes through the Rust Caddy plan and answers its outcome', function (): void {
    ($this->publication)(OperationStatus::Succeeded);

    expect(app(NodeCaddyBuilder::class)->build($this->node))->toBe(NodeCaddyBuildResult::Published);
    Http::assertSent(static fn (Request $request): bool => str_ends_with($request->url(), '/internal/caddy-build')
        && $request['node_id'] === test()->node->id);
    Http::assertNotSent(static fn (Request $request): bool => str_contains($request->body(), 'caddy.publish'));
});

it('fails a build whose admission the Rust handler refuses, before any Operation', function (): void {
    ($this->publication)(null, null, 409);

    $failure = null;
    try {
        app(NodeCaddyBuilder::class)->build($this->node);
    } catch (NodeCaddyBuildException $exception) {
        $failure = $exception;
    }

    expect($failure)->not->toBeInstanceOf(NodeCaddyBuildPending::class)
        ->and($failure?->stage)->toBe('admission')
        ->and($failure?->detail)->toContain('route.executor_unavailable')
        ->and(Operation::query()->count())->toBe(0);
});

it('fails a build whose publication Operation failed, with its error code', function (): void {
    $operation = ($this->publication)(OperationStatus::Failed, 'config.validate_failed');

    expect(fn () => app(NodeCaddyBuilder::class)->build($this->node))
        ->toThrow(NodeCaddyBuildException::class, "Caddy publication Operation [{$operation->id}] failed: config.validate_failed.");
});

it('reports a publication still running when the wait ends as pending, with its Operation', function (): void {
    Sleep::fake(syncWithCarbon: true);
    $operation = ($this->publication)(OperationStatus::Running);

    $pending = null;
    try {
        app(NodeCaddyBuilder::class)->build($this->node);
    } catch (NodeCaddyBuildPending $exception) {
        $pending = $exception;
    }

    expect($pending?->operationId)->toBe($operation->id)
        ->and($operation->fresh()->status)->toBe(OperationStatus::Running);
});

it('keeps each caller\'s own error code for a refused or failed publication', function (string $caller, ?OperationStatus $status, int $http): void {
    ($this->publication)($status, $status === null ? null : 'config.apply_failed', $http);
    $failure = null;
    try {
        match ($caller) {
            'app-dev' => app(RemoteAppDevCaddyManager::class)->build($this->node),
            'app-prod' => app(RemoteAppProdCaddyManager::class)->remove($this->node),
            'websocket' => app(NativeWebSocketPublicationManager::class)->remove($this->node),
        };
    } catch (Throwable $exception) {
        $failure = $exception;
    }

    $code = match ($caller) {
        'app-dev' => $failure instanceof RuntimeConvergenceException ? $failure->errorCode : null,
        'app-prod' => $failure instanceof RuntimeConvergenceException ? $failure->errorCode : null,
        'websocket' => $failure instanceof NodeRoleOperationException ? $failure->underlyingErrorCode : null,
    };
    expect($code)->toBe(match ($caller) {
        'app-dev' => CaddyRoleFailure::code(RoleName::AppDev),
        'app-prod' => 'app-prod.caddy_config_failed',
        'websocket' => 'websocket.caddy_publication_failed',
    })->and(NodeCaddyBuildException::detailsIn($failure)['stage'] ?? null)->toBe($status === null ? 'admission' : 'publish');
})->with(['app-dev', 'app-prod', 'websocket'])->with([
    'refused' => [null, 409],
    'failed' => [OperationStatus::Failed, 202],
]);

it('puts the ai-router settings back when setup\'s publication did not happen, and keeps them while it is pending', function (string $code, bool $kept): void {
    $cache = DatabaseConnection::query()->create(['slug' => 'router-cache', 'driver' => DatabaseDriver::Redis, 'host' => '10.44.0.9', 'port' => 6379, 'database' => '0']);
    app()->instance(AiRouterPublicationManager::class, new readonly class($code) implements AiRouterPublicationManager
    {
        public function __construct(private string $code) {}

        public function converge(Node $node, ?Route $takeover = null): void
        {
            throw new ResourceOperationException($this->code, 'publication', $this->code === 'ai_router.caddy_publication_pending' ? 409 : 422);
        }

        public function remove(Node $node): void {}
    });
    $data = new EnableAiRouterData($this->node->id, $cache->slug, 'http://10.44.0.9:8317', 'inert-key');

    expect(fn () => app(EnableAiRouterAction::class)->execute($data))->toThrow(ResourceOperationException::class);

    $state = app(AiRouterState::class);
    expect($state->enabled())->toBe($kept)
        ->and($state->nodeId())->toBe($kept ? $this->node->id : null)
        ->and($state->cacheConnection())->toBe($kept ? 'router-cache' : null);
})->with([
    'certificate failed' => ['ai_router.certificate_publication_failed', false],
    'Caddy publication failed' => ['ai_router.caddy_publication_failed', false],
    'Caddy publication pending' => ['ai_router.caddy_publication_pending', true],
]);

it('reads the ai-router status without a snapshot when the shared cache cannot be read', function (): void {
    app()->instance(AiRouterCache::class, new class implements AiRouterCache
    {
        public function get(string $key): ?string
        {
            throw new RuntimeException('Could not reach shared Valkey.');
        }

        public function renameCollectorKeys(string $from, string $to): void {}

        public function put(string $key, string $value, ?int $seconds = null): void {}
    });

    expect(app(ShowAiRouterStatusAction::class)->execute()->collectedAt)->toBeNull();
});

it('keeps the websocket Route publisher\'s code for a refused or failed publication', function (?OperationStatus $status, int $http): void {
    ($this->publication)($status, $status === null ? null : 'config.apply_failed', $http);
    $route = new Route(['domain' => 'ws.example.test']);
    $site = new DevelopmentSite($this->node->id, '10.44.0.7', 'default', '/home/orbit/projects/ws', '/home/orbit/projects/ws/public', null, 'ws.example.test');

    $failure = null;
    try {
        app(RoutePublicationSites::class)->render(collect([$site]),
            static fn () => app(NativeWebSocketRoutePublisher::class)->publish($route));
    } catch (ResourceOperationException $exception) {
        $failure = $exception;
    }

    expect($failure?->errorCode)->toBe('websocket.route_publication_failed')
        ->and($failure?->getPrevious())->toBeInstanceOf(NodeCaddyBuildException::class)
        ->and(NodeCaddyBuildException::detailsIn($failure)['stage'] ?? null)->toBe($status === null ? 'admission' : 'publish');
})->with(['refused' => [null, 409], 'failed' => [OperationStatus::Failed, 202]]);

it('answers ai-router\'s pending publication as ai_router.caddy_publication_pending with its Operation', function (): void {
    Sleep::fake(syncWithCarbon: true);
    $operation = ($this->publication)(OperationStatus::Running);

    $pending = null;
    try {
        app(NativeAiRouterPublicationManager::class)->remove($this->node);
    } catch (ResourceOperationException $exception) {
        $pending = $exception;
    }

    expect($pending?->errorCode)->toBe('ai_router.caddy_publication_pending')
        ->and($pending?->status)->toBe(409)
        ->and($pending?->details)->toBe(['operation_id' => $operation->id]);
});

it('binds the executor builder for every caller', function (): void {
    expect(app(NodeCaddyBuilds::class))->toBeInstanceOf(NodeCaddyBuilder::class);
});
