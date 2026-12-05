<?php

declare(strict_types=1);

use App\Actions\Fleet\AdmitFleetCliAction;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Providers\Domains\FleetServiceProvider;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

dataset('fleetCliMissingExecutor', [
    'no report' => [[], []],
    'no download action' => [['executable.inspect', 'file.read', 'file.ensure'], ['file.download.ensure_expected_digest', 'file.ensure_expected_link', 'file.read_entries']],
    'no expected-link feature' => [['executable.inspect', 'file.read', 'file.download.ensure', 'file.ensure'], ['file.download.ensure_expected_digest', 'file.read_entries']],
]);

beforeEach(function (): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-fleet-cli-test-');
    if ($database === false) {
        throw new RuntimeException('Could not create the SQLite fixture database.');
    }
    MigratedDatabaseCopy::write($database);
    $this->manifest = tempnam(sys_get_temp_dir(), 'orbit-fleet-cli-release-');
    file_put_contents($this->manifest, json_encode(['number' => 9001, 'checksums_url' => 'https://example.test/SHA256SUMS',
        'assets' => [['platform' => 'linux-x86_64', 'url' => 'https://example.test/orbit', 'sha256' => str_repeat('c', 64)]]], JSON_THROW_ON_ERROR));
    config([
        'database.connections.sqlite.database' => $database,
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'app.version' => str_repeat('c', 40),
    ]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
        unlink($this->manifest);
    });
    $store = stat($database);
    Http::fake(['*/engine/local-plans' => Http::response([
        'plans' => ['fleet.cli_converge.r1'], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
    ]), '*/engine/event' => Http::response(status: 204)]);
    Queue::fake();
    $node = static fn (string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address, 'architecture' => 'x86_64',
        'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->gateway = $node('gateway', '10.44.0.1');
    $this->gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($this->gateway);
    $this->runner = $node('runner', '10.44.0.2');
    $this->runner->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->runner->roles()->create(['role' => RoleName::CiRunner, 'status' => 'active']);
    $this->plain = $node('plain', '10.44.0.3');
    $this->plain->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->actions = ['executable.inspect', 'file.read', 'file.download.ensure', 'file.ensure'];
    $this->features = ['file.download.ensure_expected_digest', 'file.ensure_expected_link', 'file.read_entries'];
    // Each Node executor's report in the NATS KV `NODES`, as EngineBus reads it; publishStart and other requests answer a sequence.
    $this->reports = function (array $actions, array $features): void {
        $report = json_encode(['actions' => $actions, 'node_targets' => $actions, 'features' => $features], JSON_THROW_ON_ERROR);
        $client = new class($report) extends Basis\Nats\Client
        {
            public function __construct(private string $report) {}

            public function ping(): bool
            {
                return true;
            }

            public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
            {
                return new Basis\Nats\Message\Payload(str_contains($name, 'KV_NODES') ? $this->report : '{"seq":1}');
            }
        };
        config(['orbit.engine.nats.seed' => App\Infrastructure\Engine\NatsCredentials::newSeed()]);
        app()->instance(App\Infrastructure\Engine\EngineBus::class, new App\Infrastructure\Engine\EngineBus(static fn (): Basis\Nats\Client => $client));
    };
    $this->staticRelease = function (): void {
        config(['fleet.static_cli_release' => $this->manifest]);
        (new FleetServiceProvider(app()))->register();
    };
});


it('ends a fleet with nothing to install on the Gateway engine, with no Swamp run', function (): void {
    ($this->reports)([], []);

    $operation = app(AdmitFleetCliAction::class)->fleet([$this->plain->id]);

    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and($operation->node_id)->toBe($this->gateway->id)
        ->and($operation->input['nodes'][0])->toMatchArray(['node_id' => $this->plain->id, 'skip_reason' => 'cli_not_required', 'plan_error' => null])
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('name')->all())->toBe([$this->plain->id.'-inspect']);
    Queue::assertNotPushed(StartAdmittedSwampRun::class);
});

it('plans the full CLI install for a CI runner whose executor reports every action and feature', function (): void {
    ($this->staticRelease)();
    ($this->reports)($this->actions, $this->features);

    $operation = app(AdmitFleetCliAction::class)->fleet([$this->runner->id]);

    $id = $this->runner->id;
    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->pluck('name')->all())->toBe(array_map(
        static fn (string $phase): string => $id.'-'.$phase,
        ['inspect', 'link-before', 'disk-before', 'download', 'candidate', 'publish', 'link-after', 'active', 'directory', 'profile', 'directory-after', 'profile-after'],
    ))
        ->and($operation->input['nodes'][0]['release'])->toMatchArray(['url' => 'https://example.test/orbit', 'sha256' => str_repeat('c', 64)])
        ->and($operation->state['engine']['receipt_plan']['steps'][$id.'-download']['input']['url'])->toBe('https://example.test/orbit')
        ->and($operation->state)->not->toHaveKey('swamp_start');
    Queue::assertNotPushed(StartAdmittedSwampRun::class);
});

it('refuses with fleet.executor_unavailable and records nothing when a Node to install lacks the executor', function (array $actions, array $features): void {
    ($this->staticRelease)();
    ($this->reports)($actions, $features);

    $refusal = null;
    try {
        app(AdmitFleetCliAction::class)->fleet([$this->runner->id, $this->plain->id]);
    } catch (ResourceOperationException $exception) {
        $refusal = $exception;
    }

    expect($refusal?->errorCode)->toBe('fleet.executor_unavailable')
        ->and($refusal?->status)->toBe(409)
        ->and($refusal?->details)->toBe(['node_id' => $this->runner->id])
        ->and(Operation::query()->count())->toBe(0)
        ->and(OperationEngineStep::query()->count())->toBe(0)
        ->and(DB::table('fleet_publication_leases')->count())->toBe(0);
    Queue::assertNotPushed(StartAdmittedSwampRun::class);
})->with('fleetCliMissingExecutor');

it('fails a Node whose admitted row cannot be planned at admission, without an order', function (): void {
    ($this->staticRelease)();
    ($this->reports)($this->actions, $this->features);
    Node::withoutEvents(fn () => $this->runner->forceFill(['user' => 'root'])->save());

    $operation = app(AdmitFleetCliAction::class)->fleet([$this->runner->id]);

    expect($operation->input['nodes'][0]['plan_error'])->toBe('fleet.cli_plan_failed')
        ->and($operation->state['engine']['receipt_plan']['steps'])->toBe([$this->runner->id.'-inspect' => [
            'node' => $this->runner->id, 'action' => 'executable.inspect', 'input' => [], 'skip' => null, 'plan_error' => 'fleet.cli_plan_failed',
        ]]);
});

it('refuses an empty fleet before recording anything', function (): void {
    ($this->reports)($this->actions, $this->features);
    $this->runner->roles()->delete();
    $this->plain->roles()->delete();

    expect(fn () => app(AdmitFleetCliAction::class)->fleet())
        ->toThrow(ResourceOperationException::class, 'The fleet has no eligible member to converge.');
    expect(Operation::query()->count())->toBe(0);
});
