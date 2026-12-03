<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Fleet\RustFleetCapture;
use App\Domain\Fleet\RustFleetReboot;
use App\Domain\Gateway\GatewayServingHost;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;

it('admits explicit held Nodes through PHP and projects the ordered Rust result', function (): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-held-reboot-test-');
    config([
        'database.connections.sqlite.database' => $database,
        'fleet.reboot' => true,
        'orbit.rust_held_fleet_reboot' => true,
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
    });
    expect(Artisan::call('migrate', ['--force' => true]))->toBe(0);
    $node = static fn (string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit', 'reboot_hold' => true,
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $gateway = $node('gateway', '10.44.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($gateway);
    $due = $node('due', '10.44.0.2');
    $absent = $node('absent', '10.44.0.3');
    $store = stat($database);
    Http::fake(['*/engine/local-plans' => Http::response([
        'plans' => ['fleet.reboot.held.r1'], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
    ]), '*/engine/event' => Http::response(status: 204)]);
    Queue::fake();
    $bus = $this->mock(MachineBus::class);
    $reads = ['machine.boot.read', 'machine.kernel.read', 'file.stat', 'systemd.unit.failed_list'];
    foreach ([$due, $absent] as $target) {
        $bus->shouldReceive('nodeActions', 'nodeTargetActions')->with($target->id)->andReturn($reads);
    }
    $bus->shouldReceive('publishStart')->once();

    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $request = ['node_ids' => [$absent->id, $due->id]];
    $headers = ['Idempotency-Key' => 'held-reboot'];
    $id = $this->postJson('/api/v1/fleet/reboot', $request, $headers)->assertAccepted()->json('data.id');
    $this->postJson('/api/v1/fleet/reboot', $request, $headers)->assertAccepted()->assertJsonPath('data.id', $id);
    Queue::assertNotPushed(StartAdmittedSwampRun::class);
    $operation = Operation::query()->findOrFail($id);
    expect(RustFleetReboot::owns($operation))->toBeTrue()
        ->and($operation->input['intent']['order'])->toBe([$due->id, $absent->id])
        ->and($operation->state['engine']['reboot_observations'])->toBe([]);

    $now = now()->getTimestampMs();
    $state = $operation->state;
    $state['engine'] = [...$state['engine'], 'started_ms' => $now - 1000, 'finished_ms' => $now, 'instance_outcome' => [
        'status' => 'succeeded',
        'result' => ['nodes' => [
            ['node_id' => $due->id, 'outcome' => 'deferred', 'reason' => 'operator_hold', 'due_since' => now()->toIso8601ZuluString()],
            ['node_id' => $absent->id, 'outcome' => 'not_due'],
        ]],
    ]];
    $operation->forceFill(['status' => 'running', 'state' => $state])->save();
    expect(app(RustEngineWorker::class)->deliverIfOwned($id, 'event', [
        'subject' => 'orbit.engine.start', 'operation' => $id,
    ], 'fleet.reboot'))->toBeTrue();

    $this->getJson('/api/v1/operations/'.$id)->assertOk()
        ->assertJsonPath('data.status', 'succeeded')
        ->assertJsonPath('data.result.nodes.0.outcome', 'deferred')
        ->assertJsonPath('data.result.nodes.0.reason', 'operator_hold')
        ->assertJsonPath('data.result.nodes.0.reboot_hold', true)
        ->assertJsonPath('data.result.nodes.1.outcome', 'not_due')
        ->assertJsonPath('data.result.nodes.1.reboot_hold', true);
});

it('preserves single-node multipart reboot targets through RouteRustFamily and ordinary Gateway admission', function (): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-multipart-reboot-test-');
    config([
        'database.connections.sqlite.database' => $database,
        'fleet.reboot' => true,
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
    });
    expect(Artisan::call('migrate', ['--force' => true]))->toBe(0);

    $node = static fn (string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit', 'reboot_hold' => true,
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $gateway = $node('gateway', '10.44.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($gateway);
    $due = $node('due', '10.44.0.2');
    $other = $node('other', '10.44.0.3');

    $server = [
        'REMOTE_ADDR' => $gateway->wireguard_ip,
        'HTTP_ACCEPT' => 'application/json',
        'CONTENT_TYPE' => 'multipart/form-data; boundary=orbit',
        'CONTENT_LENGTH' => '138',
    ];
    $parameters = ['node_ids' => [(string) $due->id]];

    // Through RouteRustFamily when PHP SAPI has consumed php://input into $request->post().
    config(['orbit.rust_families' => 'fleet', 'orbit.rust_socket' => '/test/fleet.sock']);
    $relayedBody = null;
    $relayedHeaders = [];
    Http::fake(static function (Request $request) use (&$relayedBody, &$relayedHeaders) {
        $relayedBody = $request->body();
        $relayedHeaders = $request->headers();

        return Http::response(['data' => ['id' => 99]], 202);
    });

    $this->call('POST', '/api/v1/fleet/reboot', parameters: $parameters, server: $server, content: '')
        ->assertAccepted()
        ->assertJsonPath('data.id', 99);

    expect($relayedBody)->toBeString();
    $decoded = json_decode((string) $relayedBody, true, flags: JSON_THROW_ON_ERROR);
    expect($decoded)->toBe(['node_ids' => [(string) $due->id]])
        ->and($relayedHeaders['Content-Type'] ?? null)->toBe(['application/json'])
        ->and($relayedHeaders)->not->toHaveKey('X-Orbit-Ingress-Multipart-Length');

    $captured = app(RustFleetCapture::class)->capture([
        'action' => 'reboot',
        'node_ids' => array_map('intval', $decoded['node_ids']),
    ]);
    expect($captured['ok'])->toBeTrue()
        ->and($captured['input']['intent']['order'])->toBe([$due->id]);

    // Through the ordinary Gateway admission path, the admitted Operation targets only $due.
    config(['orbit.rust_families' => '']);
    Queue::fake();

    $id = $this->call('POST', '/api/v1/fleet/reboot', parameters: $parameters, server: $server, content: '')
        ->assertAccepted()
        ->json('data.id');

    $operation = Operation::query()->findOrFail($id);
    expect($operation->kind)->toBe('fleet.reboot')
        ->and($operation->input['intent']['order'])->toBe([$due->id])
        ->and($operation->input['intent']['order'])->not->toContain($other->id, $gateway->id);
});

it('rejects a truncated consumed multipart Fleet reboot at max_input_vars without forwarding to Rust', function (): void {
    config(['orbit.rust_families' => 'fleet', 'orbit.rust_socket' => '/test/fleet.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 99]], 202));

    $limit = (int) ini_get('max_input_vars');
    if ($limit <= 0) {
        $limit = 1000;
    }

    $nodeIds = array_map(static fn (int $id): string => (string) $id, range(1, $limit));
    $this->call('POST', '/api/v1/fleet/reboot', parameters: ['node_ids' => $nodeIds], server: [
        'REMOTE_ADDR' => '10.44.0.1',
        'HTTP_ACCEPT' => 'application/json',
        'CONTENT_TYPE' => 'multipart/form-data; boundary=orbit',
        'CONTENT_LENGTH' => '65536',
    ], content: '')
        ->assertUnprocessable()
        ->assertJsonPath('error.code', 'validation.failed')
        ->assertJsonStructure(['error' => ['details' => ['body']]]);

    Http::assertNothingSent();
});
