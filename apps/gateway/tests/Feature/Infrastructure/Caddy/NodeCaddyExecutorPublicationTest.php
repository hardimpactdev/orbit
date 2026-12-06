<?php

declare(strict_types=1);

use App\Domain\AppDev\PrivateDnsManager;
use App\Domain\AppDev\RuntimeConvergenceException;
use App\Domain\Certificates\GatewayCertificateIssuer;
use App\Domain\Certificates\GatewayCertificatePaths;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Nodes\NodeRoleOperationException;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\RoutePublicationSites;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentCommands\AgentCommandRunner;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\RemoteAppDevCaddyManager;
use App\Infrastructure\AppProd\RemoteAppProdCaddyManager;
use App\Infrastructure\Caddy\Build\NodeCaddyBuilder;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildException;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildPending;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildResult;
use App\Infrastructure\Caddy\Build\NodeCaddyBuilds;
use App\Infrastructure\Nodes\Roles\CaddyRoleFailure;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Processes\ProcessRunner;
use App\Infrastructure\WebSocket\NativeWebSocketPublicationManager;
use App\Infrastructure\WebSocket\NativeWebSocketRoutePublisher;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Models\RouteCustomProxy;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Sleep;
use Orbit\Extensions\AiRouter\Actions\EnableAiRouterAction;
use Orbit\Extensions\AiRouter\Actions\ShowAiRouterStatusAction;
use Orbit\Extensions\AiRouter\Data\EnableAiRouterData;
use Orbit\Extensions\AiRouter\Domain\AiRouterCache;
use Orbit\Extensions\AiRouter\Domain\AiRouterHostname;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Domain\AiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterRouteTakeover;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Infrastructure\RecordingAiRouterRuntimeLifecycle;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    // The live default: the Route family stays in PHP, so a build runs the native route.caddy_converge.
    config([
        'orbit.rust_families' => '',
        'orbit.rust_caddy_capture' => '',
        'orbit.rust_socket' => '/test/rust.sock',
        'orbit.rust_engine_socket' => '/test/engine.sock',
    ]);
    Bus::fake([StartAdmittedSwampRun::class]);
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'edge', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.7', 'architecture' => 'x86_64',
        'public_ssh_host' => '10.44.0.7', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    // The native run's end, as its projection records it: set the first time the build's wait sleeps. Without an end the
    // Operation keeps running.
    $this->native = function (?OperationStatus $end, ?string $code = null): void {
        Sleep::fake(syncWithCarbon: true);
        Sleep::whenFakingSleep(static function () use ($end, $code): void {
            $operation = Operation::query()->where('kind', 'route.caddy_converge')->latest('id')->first();
            if ($end !== null && $operation instanceof Operation && ! $operation->status->terminal()) {
                $operation->update(['status' => $end, 'error_code' => $code, 'finished_at' => now(),
                    'result' => $end === OperationStatus::Succeeded ? ['ready' => true] : null]);
            }
        });
    };
    // The Rust path: the Route family in Rust and the worker's Caddy capture configured. The Rust admission (another process)
    // answers this Operation.
    $this->publication = function (?OperationStatus $status, ?string $code = null, int $http = 202): ?Operation {
        config(['orbit.rust_families' => 'route', 'orbit.rust_caddy_capture' => '/srv/capture.php']);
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

it('publishes through the native route.caddy_converge when the Route family is not in Rust', function (): void {
    Http::fake();
    ($this->native)(OperationStatus::Succeeded);

    expect(app(NodeCaddyBuilder::class)->build($this->node))->toBe(NodeCaddyBuildResult::Published);

    $operation = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect([$operation->target_type, $operation->target_id, $operation->node_id, $operation->input['reason']])
        ->toBe(['node_route_projection', $this->node->id, $this->node->id, 'Node Caddy build']);
    Bus::assertDispatched(StartAdmittedSwampRun::class);
    Http::assertNothingSent();
});

it('returns pending at once, without polling or holding its locks, while its publication waits behind a Route write on the Node', function (): void {
    // Another whole-file writer (a Route write) holds Node N from its admission to its end.
    $holder = Operation::query()->create(['kind' => 'route.create', 'target_type' => 'route', 'target_id' => 1, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'input' => [], 'state' => []]);
    DB::table('route_publication_holds')->insert(['node_id' => $this->node->id, 'operation_id' => $holder->id]);
    Sleep::fake();

    $pending = null;
    try {
        app(NodeCaddyBuilder::class)->build($this->node);
    } catch (NodeCaddyBuildPending $exception) {
        $pending = $exception;
    }

    $build = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect($pending?->operationId)->toBe($build->id)
        ->and($build->status)->toBe(OperationStatus::Waiting)
        ->and($build->write_nodes)->toBe([$this->node->id]);
    Sleep::assertNeverSlept();

    // The Route write ends: the build is promoted and starts, rendering the Node's Caddyfile then.
    $holder->update(['status' => OperationStatus::Succeeded, 'finished_at' => now()]);
    $holds = app(RoutePublicationHolds::class);
    $holds->release($holder->id);
    $holds->promoteAndStart();
    expect($build->refresh()->status)->not->toBe(OperationStatus::Waiting);
    Bus::assertDispatched(StartAdmittedSwampRun::class);
});

it('answers each caller\'s pending publication by what follows it', function (string $caller): void {
    $holder = Operation::query()->create(['kind' => 'route.create', 'target_type' => 'route', 'target_id' => 1, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'input' => [], 'state' => []]);
    DB::table('route_publication_holds')->insert(['node_id' => $this->node->id, 'operation_id' => $holder->id]);
    Sleep::fake();

    $answer = null;
    try {
        match ($caller) {
            // A Route step verifies the site next: it answers pending and is retried.
            'route step' => app(RemoteAppDevCaddyManager::class)->build($this->node),
            // A role converge or removal goes on to its firewall step: the queued publication renders the stored state.
            'app-dev role' => app(RemoteAppDevCaddyManager::class)->remove($this->node),
            'app-prod role' => app(RemoteAppProdCaddyManager::class)->remove($this->node),
            // Private DNS may name the Node only once its site serves: the role step fails, named, for node:converge to finish.
            'websocket role' => app(NativeWebSocketPublicationManager::class)->remove($this->node),
        };
    } catch (Throwable $exception) {
        $answer = $exception;
    }

    $build = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect($build->status)->toBe(OperationStatus::Waiting);
    Sleep::assertNeverSlept();
    match ($caller) {
        'route step' => expect($answer)->toBeInstanceOf(ResourceOperationException::class)
            ->and($answer->errorCode)->toBe('caddy.publication_pending')
            ->and($answer->status)->toBe(409)
            ->and($answer->details)->toBe(['operation_id' => $build->id]),
        'app-dev role', 'app-prod role' => expect($answer)->toBeNull(),
        'websocket role' => expect($answer)->toBeInstanceOf(NodeRoleOperationException::class)
            ->and($answer->underlyingErrorCode)->toBe('caddy.publication_pending')
            ->and($answer->step)->toBe('websocket-caddy'),
    };
})->with(['route step', 'app-dev role', 'app-prod role', 'websocket role']);

it('lets a websocket attachment through while its publication is queued: nothing follows the publish', function (): void {
    $holder = Operation::query()->create(['kind' => 'route.create', 'target_type' => 'route', 'target_id' => 1, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'input' => [], 'state' => []]);
    DB::table('route_publication_holds')->insert(['node_id' => $this->node->id, 'operation_id' => $holder->id]);
    Sleep::fake();
    $site = new DevelopmentSite($this->node->id, '10.44.0.7', 'default', '/home/orbit/projects/ws', '/home/orbit/projects/ws/public', null, 'ws.example.test');

    app(RoutePublicationSites::class)->render(collect([$site]),
        static fn () => app(NativeWebSocketRoutePublisher::class)->publish(new Route(['domain' => 'ws.example.test'])));

    expect(Operation::query()->where('kind', 'route.caddy_converge')->sole()->status)->toBe(OperationStatus::Waiting);
});

it('runs the native publication while the Rust worker has no Caddy capture, even with the Route family in Rust', function (): void {
    config(['orbit.rust_families' => 'route']);
    Http::fake();
    ($this->native)(OperationStatus::Succeeded);

    expect(app(NodeCaddyBuilder::class)->build($this->node))->toBe(NodeCaddyBuildResult::Published)
        ->and(Operation::query()->where('kind', 'route.caddy_converge')->count())->toBe(1);
    Http::assertNothingSent();
});

it('fails a build whose native publication failed, with its error code', function (): void {
    ($this->native)(OperationStatus::Failed, 'route.caddy_validate_failed');

    expect(fn () => app(NodeCaddyBuilder::class)->build($this->node))
        ->toThrow(NodeCaddyBuildException::class, 'failed: route.caddy_validate_failed.');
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
    ($this->native)(null);

    $pending = null;
    try {
        app(NodeCaddyBuilder::class)->build($this->node);
    } catch (NodeCaddyBuildPending $exception) {
        $pending = $exception;
    }

    $operation = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect($pending?->operationId)->toBe($operation->id)
        ->and($operation->status->terminal())->toBeFalse();
});

it('keeps each caller\'s own error code for a refused or failed publication', function (string $caller, ?OperationStatus $status, int $http): void {
    // Refused: the Rust admission declines; failed: the native publication fails.
    $status === null ? ($this->publication)(null, null, $http) : ($this->native)($status, 'route.caddy_apply_failed');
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

    expect(fn () => app(EnableAiRouterAction::class)->execute($data))->toThrow(ResourceOperationException::class, 'publication');

    $state = app(AiRouterState::class);
    // A pending publication lands from the stored state, so the collector converges regardless and the 409 comes last.
    expect(app(RecordingAiRouterRuntimeLifecycle::class)->converged)->toBe($kept)
        ->and($state->enabled())->toBe($kept)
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
    // Refused: the Rust admission declines; failed: the native publication fails.
    $status === null ? ($this->publication)(null, null, $http) : ($this->native)($status, 'route.caddy_apply_failed');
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
    ($this->native)(null);

    $pending = null;
    try {
        app(NativeAiRouterPublicationManager::class)->remove($this->node);
    } catch (ResourceOperationException $exception) {
        $pending = $exception;
    }

    $operation = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect($pending?->errorCode)->toBe('ai_router.caddy_publication_pending')
        ->and($pending?->status)->toBe(409)
        ->and($pending?->details)->toBe(['operation_id' => $operation->id]);
});

it('answers a setup that published even when the shared cache cannot be read', function (): void {
    $cache = DatabaseConnection::query()->create(['slug' => 'router-cache', 'driver' => DatabaseDriver::Redis, 'host' => '10.44.0.9', 'port' => 6379, 'database' => '0']);
    app()->instance(AiRouterCache::class, new class implements AiRouterCache
    {
        public function get(string $key): ?string
        {
            throw new RuntimeException('Could not reach shared Valkey.');
        }

        public function renameCollectorKeys(string $from, string $to): void {}

        public function put(string $key, string $value, ?int $seconds = null): void {}
    });

    $status = app(EnableAiRouterAction::class)->execute(new EnableAiRouterData($this->node->id, $cache->slug, 'http://10.44.0.9:8317', 'inert-key'));

    expect($status->enabled)->toBeTrue()->and($status->collectedAt)->toBeNull()
        ->and(app(AiRouterState::class)->enabled())->toBeTrue();
});

it('keeps the taken-over Route withdrawn while the collector publication is pending, and restores it when it failed', function (bool $pending): void {
    $route = Route::query()->create(['kind' => 'custom_proxy', 'domain' => AiRouterHostname::Value,
        'node_id' => $this->node->id, 'publication' => 'private', 'provenance' => 'explicit', 'status' => 'pending']);
    $route->forceFill(['status' => 'active', 'sites_published' => true])->saveQuietly();
    RouteCustomProxy::query()->create(['route_id' => $route->id, 'node_id' => $this->node->id, 'process_id' => null,
        'upstream' => 'http://127.0.0.1:'.AiRouterProcess::PORT]);
    $failure = $pending ? new NodeCaddyBuildPending('edge', 41) : new NodeCaddyBuildException('edge', 'publish', 'failed');

    expect(fn () => app(AiRouterRouteTakeover::class)->publish($route, $this->node,
        static fn () => throw new ResourceOperationException($pending ? 'ai_router.caddy_publication_pending' : 'ai_router.caddy_publication_failed', 'build', 422, $failure)))
        ->toThrow(ResourceOperationException::class);

    $route->refresh();
    expect([$route->status->value, $route->sites_published])->toBe($pending ? ['retiring', false] : ['active', true]);
})->with(['pending' => [true], 'failed' => [false]]);

it('runs private DNS and the takeover Route removal regardless of a pending collector publication, then answers 409', function (bool $takeover): void {
    $holder = Operation::query()->create(['kind' => 'route.create', 'target_type' => 'route', 'target_id' => 1, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'input' => [], 'state' => []]);
    DB::table('route_publication_holds')->insert(['node_id' => $this->node->id, 'operation_id' => $holder->id]);
    Sleep::fake();
    $route = null;
    if ($takeover) {
        $route = Route::query()->create(['kind' => 'custom_proxy', 'domain' => AiRouterHostname::Value,
            'node_id' => $this->node->id, 'publication' => 'private', 'provenance' => 'explicit', 'status' => 'pending']);
        $route->forceFill(['status' => 'active', 'sites_published' => true])->saveQuietly();
        RouteCustomProxy::query()->create(['route_id' => $route->id, 'node_id' => $this->node->id, 'process_id' => null,
            'upstream' => 'http://127.0.0.1:'.AiRouterProcess::PORT]);
    }
    $this->mock(AgentCommandRunner::class, fn ($mock) => $mock->shouldReceive('run')->andReturn([]));
    // The takeover Route removal's own private DNS publication fails at the process boundary.
    $this->mock(ProcessRunner::class, fn ($mock) => $mock->shouldReceive('run')->andReturn(new CommandResult(1, '', 'unreachable', 0, false)));
    $directory = sys_get_temp_dir().'/ai-router-pending-'.getmypid();
    @mkdir($directory);
    file_put_contents($directory.'/cert.pem', 'certificate');
    file_put_contents($directory.'/key.pem', 'key');
    $dns = new class implements PrivateDnsManager
    {
        public int $converged = 0;

        public function converge(?Node $pendingNode = null): void
        {
            $this->converged++;
        }
    };
    $manager = app()->make(NativeAiRouterPublicationManager::class, [
        'certificates' => new readonly class($directory) implements GatewayCertificateIssuer
        {
            public function __construct(private string $directory) {}

            public function issue(string $hostname, string $wireguardIp): GatewayCertificatePaths
            {
                return new GatewayCertificatePaths($this->directory.'/key.pem', $this->directory.'/cert.pem');
            }
        },
        'dns' => $dns,
    ]);

    $answer = null;
    try {
        $manager->converge($this->node, $route);
    } catch (RuntimeException $exception) {
        $answer = $exception;
    }

    $build = Operation::query()->where('kind', 'route.caddy_converge')->sole();
    expect($build->status)->toBe(OperationStatus::Waiting)->and($dns->converged)->toBe(1);
    if ($takeover) {
        // The Route removal ran after the pending publish: here it stops at its own private DNS step, and that failure surfaces
        // as it is. The Route stays withdrawn for the queued publication.
        expect($answer)->toBeInstanceOf(RuntimeConvergenceException::class)
            ->and($answer->step)->toBe('private-dns')
            ->and(Route::query()->findOrFail($route->id)->sites_published)->toBeFalse();
    } else {
        expect($answer)->toBeInstanceOf(ResourceOperationException::class)
            ->and($answer->errorCode)->toBe('ai_router.caddy_publication_pending')
            ->and($answer->status)->toBe(409)
            ->and($answer->details)->toBe(['operation_id' => $build->id]);
    }
})->with(['without a takeover' => [false], 'with a takeover' => [true]]);

it('binds the executor builder for every caller', function (): void {
    expect(app(NodeCaddyBuilds::class))->toBeInstanceOf(NodeCaddyBuilder::class);
});
