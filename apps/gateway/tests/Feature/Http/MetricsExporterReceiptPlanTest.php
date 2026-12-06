<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->database = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-exporter-plan-');
    MigratedDatabaseCopy::write($this->database);
    config(['database.connections.sqlite.database' => $this->database, 'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(function (): void {
        DB::purge('sqlite');
        unlink($this->database);
    });
    $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->gateway = $node('gateway', '10.44.0.1');
    $this->gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $this->gateway->roles()->create(['role' => RoleName::Metrics, 'status' => 'active']);
    $this->member = $node('member', '10.44.0.2');
    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip]);
    $this->preferences = app(ExporterPreferenceRepository::class);
    $this->preferences->put($this->member->id, ExporterPreference::Disabled);
    $store = stat($this->database);
    Http::fake(['*/engine/local-plans' => Http::response(['plans' => ['metrics.exporter_enable.r1'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
    Bus::fake();
});

/** Every Node reports `$actions` and `$features`; reads answer the package absent, every path absent, and prometheus.yml as `old`. */
function exporterNodes(array $actions, array $features): void
{
    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturn(new Payload(json_encode(['actions' => $actions, 'node_targets' => $actions, 'features' => $features], JSON_THROW_ON_ERROR)));
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
    $gateway = test()->gateway->id;
    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(static fn (int $node, array $orders): array => array_map(
        static function ($order, int $index) use ($node, $gateway): array {
            [$action, $value] = match (true) {
                $node === $gateway => ['file.read', ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', "old\n"), 'uid' => 0, 'gid' => 0, 'mode' => '0644']],
                $index === 0 => ['package.read', ['present' => false, 'held' => false, 'coordinate' => null]],
                default => ['file.read', ['state' => 'absent']],
            };

            return ['status' => 'output', 'action' => $action, 'target' => (string) $node, 'operation' => $order->operation, 'stdout' => json_encode($value, JSON_THROW_ON_ERROR)];
        }, $orders, array_keys($orders)));
}

const ExporterMemberActions = ['apt.candidates_install', 'config.apply', 'file.delete_if_digest', 'file.download.ensure', 'file.ensure',
    'file.read', 'package.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.restart', 'ufw.ensure_rule',
    'docker.container.signal', 'docker.promtool.validate', 'file.overwrite_in_place', 'http.probe'];
const ExporterFeatures = ['file.download.ensure_expected_digest', 'systemd.manager.ensure_files', 'ufw.ensure_rule_untagged_input', 'docker.promtool.validate_rules'];

it('refuses a member whose executor lacks the host actions, recording nothing and pointing to a converge', function (): void {
    exporterNodes(['file.read', 'ufw.ensure_rule'], []);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()
        ->assertJsonPath('error.code', 'metrics.executor_unavailable')
        ->assertJsonPath('error.details.converge.0.node_id', $this->member->id);

    expect(Operation::query()->count())->toBe(0)
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Disabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('binds the member and Metrics Node steps under the Metrics fence, with no Swamp run', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])->assertAccepted()->json('data.id');

    $operation = Operation::query()->findOrFail($id);
    $steps = $operation->state['engine']['receipt_plan']['steps'];
    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and($operation->lock_key)->toBe(MetricsMutationFence::LockKey)
        ->and($operation->node_id)->toBe($this->member->id)
        ->and($steps['install-exporter-package']['action'])->toBe('apt.candidates_install')
        ->and($steps['install-exporter-package']['node'])->toBe($this->member->id)
        ->and($steps['publish-prometheus']['action'])->toBe('file.overwrite_in_place')
        ->and($steps['publish-prometheus']['input']['from_sha256'])->toBe(hash('sha256', "old\n"))
        ->and($steps['publish-prometheus']['node'])->toBe($this->gateway->id)
        ->and($steps['reload-prometheus']['action'])->toBe('docker.container.signal')
        ->and($steps['reload-prometheus']['input']['signal'])->toBe('HUP')
        ->and($steps['remove-prometheus-candidate']['cleanup_after'])->toBe('stage-prometheus')
        ->and($steps['scrape-target']['input']['contains'])->toBe(['"10.44.0.2:9100"'])
        ->and(collect($steps)->filter(fn (array $step): bool => $step['action'] === 'ufw.ensure_rule')->every(
            fn (array $step): bool => $step['input']['comment'] === '' && $step['input']['destination'] === 'any' && $step['input']['source'] === '10.44.0.1'))->toBeTrue()
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Enabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('refuses while another Metrics Operation holds the fence', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures);
    Operation::query()->create(['kind' => 'metrics.credentials_reset', 'target_type' => 'metrics', 'target_id' => $this->gateway->id,
        'node_id' => $this->gateway->id, 'input' => [], 'status' => 'running', 'lock_key' => MetricsMutationFence::LockKey]);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    expect(Operation::query()->count())->toBe(1);
});
