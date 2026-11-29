<?php

declare(strict_types=1);

use App\Actions\Routes\RouteMutationState;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\NativeRouteUpdateInput;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Database\Events\TransactionBeginning;
use Illuminate\Database\Events\TransactionCommitted;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Queue;

uses(LazilyRefreshDatabase::class);

/** A bus whose Nodes report every action and feature, and that keeps the orders it publishes. */
final class BindLockBus implements MachineBus
{
    /** @var list<int> */
    public array $orders = [];

    public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
    {
        if ($claim === null || $claim()) {
            $this->orders[] = $node;
        }
    }

    public function publishStart(int $operation): void {}

    public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

    public function nudge(int $operation, string $id): void {}

    public function putContent(int $node, string $content): array
    {
        return ['sha256' => hash('sha256', $content)];
    }

    public function nodeActions(int $node): array
    {
        return ['tls.ensure_csr', 'account.read', 'file.read', 'file.ensure', 'dotenv.ensure', 'config.apply', 'systemd.unit.ensure', 'ca.trust.ensure', 'http.probe'];
    }

    public function nodeFeatures(int $node): array
    {
        return [RouteEngineFlow::CsrFeature];
    }

    public function nodeTargetActions(int $node): array
    {
        return [];
    }

    public function nodeClock(int $node): ?bool
    {
        return null;
    }
}

beforeEach(function (): void {
    Queue::fake();
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-root-certificate');
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())), 'orbit.engine.kinds' => ['route.update']]);
    $this->bus = new BindLockBus;
    $this->app->instance(MachineBus::class, $this->bus);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'update-node', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key', 'ssh_host_fingerprint' => 'fixture']));
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $control = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'control', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-control-key']));
    $control->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $this->site = function (string $slug, string $domain): Route {
        $project = Project::query()->create(['name' => $slug, 'slug' => $slug, 'type' => 'node-package',
            'repository_url' => "https://github.com/example/{$slug}.git", 'default_branch' => 'main', 'root' => 'public']);
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->node->id, 'name' => $slug,
            'checkout_path' => "/home/orbit/apps/{$slug}", 'status' => 'active', 'source_layout' => 'worktree', 'root' => 'public',
            'branch' => 'main', 'starting_commit' => str_repeat('a', 40)]);
        $route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $this->node->id,
            'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);

        return $route->refresh();
    };
    // An admitted, queued update of shop.fixture.test to store.fixture.test, as AdmitRouteOperationAction records it.
    $this->admit = function (): Operation {
        $route = ($this->site)('shop', 'shop.fixture.test');
        $candidate = app(RouteMutationState::class)->reserve($route, 'store.fixture.test');
        $input = ['mode' => 'replace_domain', 'domain' => 'store.fixture.test', 'publication' => 'private', 'web_root' => null,
            'candidate_route_id' => $candidate->id, 'allow_generated' => false];
        $capture = app(NativeRouteUpdateInput::class)->capture($route->refresh()->load('targets.instance.node'), $input);

        return Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Queued, 'target_type' => 'route',
            'target_id' => $route->id, 'node_id' => null, 'input' => [...$input, 'route_update' => $capture['intent'], 'execution_secrets' => []], 'state' => []]);
    };
    // A refused recheck ends the Operation with its own code, frees its lock and Nodes, sends no order and writes no Route.
    $this->refused = function (Operation $operation, array $routes): void {
        $operation->refresh();
        expect($operation->status)->toBe(OperationStatus::Failed)
            ->and($operation->error_code)->toBe('route.publication_stale')
            ->and($operation->result)->toBe(['error_code' => 'route.publication_stale', 'failed_step' => 'Check the Route Nodes'])
            ->and($operation->lock_key)->toBeNull()
            ->and($this->bus->orders)->toBe([])
            ->and(Route::query()->orderBy('id')->get()->map->getAttributes()->all())->toBe($routes);
    };
    // Each outermost transaction's hold in ms, and whether it read the catalog (route_targets) while it held the lock.
    $this->holds = [];
    $outside = DB::transactionLevel();
    $began = null;
    $planned = false;
    Event::listen(TransactionBeginning::class, function () use (&$began, &$planned, $outside): void {
        if (DB::transactionLevel() === $outside + 1) {
            [$began, $planned] = [hrtime(true), false];
        }
    });
    Event::listen(QueryExecuted::class, function (QueryExecuted $query) use (&$planned, $outside): void {
        if (DB::transactionLevel() > $outside && str_contains($query->sql, 'route_targets')) {
            $planned = true;
        }
    });
    Event::listen(TransactionCommitted::class, function () use (&$began, &$planned, $outside): void {
        if (DB::transactionLevel() === $outside && $began !== null) {
            $this->holds[] = ['ms' => (hrtime(true) - $began) / 1e6, 'planned' => $planned];
            $began = null;
        }
    });
});

it('binds a large Node\'s update without planning in the write transaction, and plans in its first step with no transaction held', function (): void {
    foreach (range(1, 125) as $index) {
        ($this->site)("sibling{$index}", "sibling{$index}.fixture.test");
    }
    $operation = ($this->admit)();
    $lines = substr_count(app(NodeCaddyfileRenderer::class)->render($this->node)->content, "\n");

    $this->holds = [];
    app(StartSwampRun::class)->start($operation);
    $bind = $this->holds;

    $this->holds = [];
    $started = hrtime(true);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $check = (hrtime(true) - $started) / 1e6;

    $current = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'current')->sole();
    fwrite(STDERR, sprintf("\nbind lock: %d-line Caddyfile, longest bind hold %.1f ms, current step %.1f ms, longest hold during it %.1f ms\n",
        $lines, max(array_column($bind, 'ms')), $check, max(array_column($this->holds, 'ms'))));
    expect($lines)->toBeGreaterThan(4000)
        ->and($operation->refresh()->lock_key)->not->toBeNull()
        ->and(array_filter($bind, static fn (array $hold): bool => $hold['planned']))->toBe([])
        ->and(max(array_column($bind, 'ms')))->toBeLessThan(1000)
        ->and($current->status)->toBe('done')
        ->and(array_filter($this->holds, static fn (array $hold): bool => $hold['planned']))->toBe([])
        ->and(max(array_column($this->holds, 'ms')))->toBeLessThan(1000)
        ->and($this->bus->orders)->not->toBe([]);
});

it('refuses a sibling Route published between admission and bind at the first step, before any Node order, and changes no Route', function (): void {
    $operation = ($this->admit)();
    ($this->site)('blog', 'blog.fixture.test');
    $routes = Route::query()->orderBy('id')->get()->map->getAttributes()->all();

    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'current')->sole()->error_code)->toBe('route.publication_stale');
    ($this->refused)($operation, $routes);
});

it('refuses a forward retry after the cutover when the replacement Route or only a sibling changed, without writing any Route', function (string $change): void {
    $first = ($this->admit)();
    $first->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'route.withdraw_failed', 'state' => ['swamp_run_id' => 'engine-'.$first->id]])->save();
    OperationEngineStep::query()->forceCreate(['operation_id' => $first->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover']);
    app(RouteUpdateEngineFlow::class)->local($first, 'cutover', new EngineRun($first->id, [], 0, null));
    $retry = Operation::query()->forceCreate([...$first->only(['kind', 'target_type', 'target_id', 'node_id', 'input']), 'status' => OperationStatus::Queued, 'state' => []]);
    $replacement = Route::query()->findOrFail($first->input['route_update']['result_route_id']);
    // Unchanged, the retry's recheck passes: the change below is what makes it stale.
    expect(RouteUpdateEngineFlow::assertCurrent($retry))->toBe('current')
        ->and($replacement->status)->toBe(RouteStatus::Active);

    $change === 'replacement' ? $replacement->update(['web_root' => 'apps/docs/public']) : ($this->site)('blog', 'blog.fixture.test');
    $routes = Route::query()->orderBy('id')->get()->map->getAttributes()->all();

    app(StartSwampRun::class)->start($retry);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $retry->id]);

    expect(array_column(OperationEngineStep::query()->where('operation_id', $retry->id)->where('status', 'failed')->get(['name'])->toArray(), 'name'))->toBe(['current']);
    ($this->refused)($retry, $routes);
    if ($change === 'replacement') {
        expect($replacement->refresh()->web_root)->toBe('apps/docs/public');
    }
})->with(['an edited replacement Route' => 'replacement', 'only a sibling Route' => 'sibling']);

it('keeps the Node hold exclusive from the bind on: a Route write admitted while the check runs is refused', function (): void {
    $operation = ($this->admit)();
    app(StartSwampRun::class)->start($operation);
    $writer = Operation::query()->forceCreate(['kind' => 'route.create', 'status' => OperationStatus::Queued, 'target_type' => 'route', 'target_id' => 999,
        'node_id' => null, 'input' => ['site_nodes' => [$this->node->id]], 'state' => []]);

    expect(fn () => RouteWriteNodes::refuseBesideEngine($writer))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'));
});

it('binds through the real engine start beside live-sized Operation history, reading no other Operation\'s input in its write transaction', function (): void {
    // About live's history (ORB-6343): 111 open or timed-out Operations holding 16 MB of input, on other Nodes than this update's.
    $other = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'other-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.77', 'public_ssh_host' => '10.44.0.77', 'user' => 'orbit']));
    $row = static fn (string $kind, OperationStatus $status, array $more = []): array => [...['kind' => $kind, 'target_type' => 'route', 'target_id' => 900, 'node_id' => $other->id,
        'input' => json_encode(['plan' => ['site_nodes' => [$other->id]], 'log' => str_repeat('x', 150_000)]), 'write_nodes' => json_encode([$other->id]),
        'status' => $status->value, 'state' => '{}', 'sequence' => 1, 'attempts' => 0, 'created_at' => now(), 'updated_at' => now(), 'error_code' => null,
        'finished_at' => null, 'lock_key' => null], ...$more];
    $kinds = ['route.create', 'route.target_set', 'route.destroy', 'tasks.start', 'instance.wake', 'node.update'];
    foreach (range(1, 95) as $index) {
        DB::table('operations')->insert($row($kinds[$index % 6], OperationStatus::Running));
    }
    foreach (range(1, 16) as $index) {
        DB::table('operations')->insert($row($kinds[$index % 6], OperationStatus::Failed, ['error_code' => 'operation.timed_out', 'finished_at' => now(),
            'lock_key' => "task:{$index}", 'state' => json_encode(['native_timeout' => ['budget_seconds' => 60]])]));
    }
    $operation = ($this->admit)();
    expect(DB::table('operations')->sum(DB::raw('length(input)')))->toBeGreaterThan(16_000_000);
    $inputs = [];
    $outside = DB::transactionLevel();
    Event::listen(QueryExecuted::class, function (QueryExecuted $query) use (&$inputs, $outside, $operation): void {
        $sql = str_replace('json_extract("input", \'$."route_update"."result_route_id"\')', '', $query->sql);
        if (DB::transactionLevel() > $outside && str_contains($sql, 'from "operations"') && (str_contains($sql, '"input"') || preg_match('/select \*|"operations"\.\*/', $sql) === 1)
            && ! in_array($operation->id, $query->bindings, true)) {
            $inputs[] = $query->sql;
        }
    });

    $this->holds = [];
    app(StartSwampRun::class)->start($operation);

    $hold = max(array_column($this->holds, 'ms'));
    fwrite(STDERR, sprintf("\nbind lock beside 16 MB of open history: longest hold %.1f ms\n", $hold));
    expect(Engine::owns($operation->refresh()))->toBeTrue()
        ->and($operation->lock_key)->not->toBeNull()
        ->and($inputs)->toBe([])
        ->and($hold)->toBeLessThan(250);
});

it('settles each host read on its JSON output and the admin read-back on its applied receipt, as a receipt-bound step', function (string $action, array $line): void {
    $operation = ($this->admit)();
    app(StartSwampRun::class)->start($operation);
    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('action', $action)->orderBy('id')->firstOrFail();
    $step->update(['status' => 'sent', 'sends' => 1, 'first_order_expires_ms' => Engine::nowMs() + 60_000]);

    app(Engine::class)->onReceipt(['node' => $step->node_id, 'line' => ['action' => $action, 'target' => $step->target, 'operation' => "{$operation->id}:{$step->name}", ...$line]]);

    expect($step->refresh()->status)->toBe('done')->and($step->error_code)->toBeNull();
})->with([
    'file.read' => ['file.read', ['status' => 'output', 'stdout' => '{"state":"absent"}']],
    'account.read' => ['account.read', ['status' => 'output', 'stdout' => '{"state":"present","uid":1000,"gid":1000,"group":"orbit","home":"/home/orbit"}']],
    'http.probe' => ['http.probe', ['status' => 'applied', 'changes' => 0]],
]);

it('fails an update bound before the host primitives on a retired action, as its chart step, and never publishes one', function (string $action, string $code): void {
    $operation = ($this->admit)();
    app(StartSwampRun::class)->start($operation);
    // The step main bound before this release, on the predating action, after the check every step waits for.
    $rows = OperationEngineStep::query()->where('operation_id', $operation->id);
    $template = (clone $rows)->where('name', 'current')->firstOrFail();
    $name = ['route.publish_site' => "site-{$this->node->id}", 'dns.publish_records' => 'dns-0', 'route.withdraw_site' => "withdraw-{$this->node->id}"][$action];
    (clone $rows)->whereNotIn('name', ['current'])->delete();
    OperationEngineStep::query()->insert([...collect($template->getAttributes())->except(['id', 'created_at', 'updated_at'])->all(),
        'name' => $name, 'action' => $action, 'node_id' => $this->node->id, 'target' => (string) $this->node->id, 'after' => json_encode(['current']), 'status' => 'pending', 'sends' => 0]);
    $before = count($this->bus->orders);

    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $this->travel(31)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    $step = (clone $rows)->where('name', $name)->sole();
    expect($step->status)->toBe('failed')->and($step->error_code)->toBe($code)
        ->and(count($this->bus->orders))->toBe($before)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed);
})->with([
    'the old site publication' => ['route.publish_site', 'route.publish_failed'],
    'the old DNS move' => ['dns.publish_records', 'private_dns.publication_failed'],
    'the old withdrawal' => ['route.withdraw_site', 'route.withdraw_failed'],
]);
