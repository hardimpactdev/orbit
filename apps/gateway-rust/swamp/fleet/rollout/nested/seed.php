<?php
declare(strict_types=1);

use App\Domain\Gateway\GatewayServingHost;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Node;
use App\Models\GatewayRelease;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Support\Facades\DB;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;
$scenario = trim(file_get_contents("$base/scenario"));
$cli = $scenario === 'cli_converge';
$conn = $scenario === 'conn_server_rollout';
$kind = $cli ? 'fleet.cli_converge' : 'fleet.rollout';
switch ($action) {
case 'seed':
    $names = $cli ? ['gateway', 'current-host', 'stale-host'] : ['gateway', 'stale-host', 'current-host'];
    if ($conn) {
        $names = ['gateway', 'stale-host'];
    }
    foreach ($names as $index => $name) {
        $pin = explode(' ', trim(file_get_contents("$base/$name.pub")));
        $ip = '192.0.2.'.($index + 1);
        $node = Node::withoutEvents(static fn () => Node::query()->create([
            'id' => $index + 1, 'name' => $name, 'wireguard_ip' => $ip, 'public_ssh_host' => $ip,
            'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
            'ssh_host_key_type' => $pin[0], 'ssh_host_key' => $pin[1],
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
        ]));
        if ($index === 0) {
            foreach (['vpn', 'gateway', 'swamp'] as $role) { $node->roles()->create(['role' => $role, 'status' => 'active']); }
            app(GatewayServingHost::class)->remember($node);
        } else {
            $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
            if ($cli) {
                $node->roles()->create(['role' => 'ci-runner', 'status' => 'active']);
            }
        }
    }
    $revision = trim(file_get_contents("$base/revision"));
    GatewayRelease::query()->create(['sha' => $revision, 'trigger' => 'auto', 'outcome' => 'verified',
        'phases' => ['verify' => ['version' => $revision]], 'duration_ms' => 0]);
    break;
case 'plan':
    if ($cli) {
        $membership = app(App\Domain\Fleet\FleetRolloutMembership::class);
        $planner = app(App\Domain\Fleet\CliConvergePlan::class);
        echo json_encode(array_map(static fn (Node $node): array => [
            'id' => $node->id, 'eligible' => $planner::required($node), ...$planner->fleetInput($node),
        ], $membership->members()), JSON_THROW_ON_ERROR);
    } else {
        echo json_encode(app(App\Actions\Fleet\FleetRolloutPlanAction::class)->execute(), JSON_THROW_ON_ERROR);
    }
    break;
case 'bus':
    file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));
    break;
case 'ready':
    $bus = app(EngineBus::class);
    $reads = $cli ? ['executable.inspect', 'file.read', 'file.download.ensure', 'file.ensure'] : ['file.read', 'file.download.ensure', 'systemd.unit.read', 'systemd.unit.executable.read', 'systemd.unit.restart'];
    $features = [];
    if ($conn) {
        $reads = ['archive.member.read', 'file.delete_if_digest', 'file.download.ensure',
            'file.ensure', 'file.read', 'http.probe', 'systemd.unit.exec_start.read'];
        $features = ['file.download.ensure_expected_digest', 'http.probe.body', 'http.probe.expect'];
    }
    $targets = $conn ? [(int) trim(file_get_contents("$base/node-id"))] : [2, 3];
    foreach ($targets as $node) {
        $bus->ensureNode($node);
        $deadline = hrtime(true) + 10_000_000_000;
        do {
            if (array_diff($reads, $bus->nodeActions($node)) === [] && array_diff($reads, $bus->nodeTargetActions($node)) === []
                && ($features === [] || array_diff($features, $bus->nodeFeatures($node)) === [])) {
                continue 2;
            }
            usleep(200_000);
        } while (hrtime(true) < $deadline);
        throw new RuntimeException("executor capability unavailable for Node $node");
    }
    break;
case 'reconcile':
    $app->call([new App\Jobs\Operations\ReconcileSwampOperations(), 'handle']);
    break;
case 'inspect':
    $operation = Operation::query()->sole();
    if ($operation->kind !== $kind || DB::getSchemaBuilder()->hasTable('fleet_publication_leases')
        && DB::table('fleet_publication_leases')->exists()) {
        throw new RuntimeException('Unexpected Operation or remaining publication lease.');
    }
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')
        ->get(['name', 'node_id', 'action', 'status', 'done_ms', 'first_sent_ms', 'first_order_expires_ms', 'output']);
    echo json_encode(['id' => $operation->id, 'owner' => $operation->state['engine']['owner'] ?? 'php',
        'run_id' => $operation->state['swamp_run_id'] ?? null, 'steps' => $steps,
        'intent' => array_map(static fn (array $node): array => [
            'id' => $node['node_id'], 'skip_reason' => $node['skip_reason'], 'cli_release' => $node['release'],
            'profile' => $node['profile'], 'agent_version' => $node['agent']['version'] ?? null,
        ], $operation->input['nodes']),
    ], JSON_THROW_ON_ERROR);
    break;
}
