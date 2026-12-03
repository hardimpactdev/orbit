<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\ContainerServer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;
use Orbit\Extensions\Conn\Models\ConnReservation;

[$script, $base, $action] = $argv;
if (preg_match('~\A/home/orbit/mig-complete-worker-[a-f0-9]{24}\z~', $base) !== 1
    || realpath($base.'/gateway.sqlite') !== $base.'/gateway.sqlite'
    || getenv('DB_DATABASE') !== $base.'/gateway.sqlite') {
    exit(2);
}

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if (DB::connection()->getDatabaseName() !== $base.'/gateway.sqlite') {
    exit(2);
}

if ($action === 'device') {
    DB::transaction(static function (): void {
        if (Node::query()->count() !== 2 || Node::query()->where('wireguard_ip', '127.0.0.3')->exists()) {
            throw new RuntimeException('Unexpected fixture Node inventory');
        }
        app(ExtensionStore::class)->set('conn', true);
        $device = Node::withoutEvents(static fn (): Node => Node::query()->create([
            'name' => 'finalize-proof-device',
            'status' => 'active',
            'platform' => 'linux',
            'wireguard_ip' => '127.0.0.3',
            'public_ssh_host' => '127.0.0.3',
            'user' => 'orbit',
        ]));
        $device->accessibleNodes()->attach(2);
        $profile = ConnProfile::query()->create(['name' => 'Finalize fixture', 'settings' => ['workspaces' => []]]);
        ConnProfileBinding::query()->create([
            'node_id' => $device->id,
            'conn_profile_id' => $profile->id,
        ]);
    });

    exit;
}

$id = $argv[3] ?? '';
if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/', $id) !== 1) {
    exit(2);
}
$reservation = ConnReservation::query()->findOrFail($id);
$instance = Instance::query()->with('runtime')->findOrFail($reservation->instance_id);
$environment = ConnEnvironment::query()->where('instance_id', $instance->id)->sole();
$device = Node::query()->where('wireguard_ip', '127.0.0.3')->sole();
$binding = ConnProfileBinding::query()->where('node_id', $device->id)->sole();
if ($reservation->node_id !== $device->id
    || $reservation->conn_profile_id !== $binding->conn_profile_id
    || $instance->runtime?->container_server !== ContainerServer::Conn
    || $instance->id !== (int) file_get_contents($base.'/high-id') + 1) {
    exit(2);
}
$create = Operation::query()->findOrFail($reservation->create_operation_id);
if ($create->kind !== 'instance.create' || $create->target_id !== $instance->id
    || $create->status->value !== 'succeeded' || ($create->input['completion_deferred'] ?? null) !== true) {
    exit(2);
}

if ($action === 'reserved') {
    if ($reservation->state !== ConnReservation::Open || $reservation->finalize_operation_id !== null
        || preg_match('/\Adraft-[0-9a-f]{8}\z/', $instance->name) !== 1) {
        exit(2);
    }
    echo json_encode(['instance_id' => $instance->id, 'draft' => $instance->name, 'branch' => $instance->branch,
        'environment' => $environment->id, 'create_operation_id' => $create->id], JSON_THROW_ON_ERROR);
    exit;
}

if ($action === 'finalized') {
    $expected = filter_var($argv[4] ?? '', FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
    $operation = Operation::query()->findOrFail($expected);
    $completion = Operation::query()->where('kind', 'instance.complete')->where('target_type', 'instance')
        ->where('target_id', $instance->id)->where('input->create_operation_id', $create->id)->sole();
    if ($reservation->state !== ConnReservation::Finalized || $reservation->finalize_operation_id !== $operation->id
        || $operation->kind !== 'instance.finalize' || $operation->target_id !== $instance->id
        || $operation->status->value !== 'succeeded' || $instance->name !== 'finalize-proof'
        || $instance->branch !== 'finalize-proof' || $completion->status->value !== 'queued') {
        exit(2);
    }
    echo json_encode(['instance_id' => $instance->id, 'environment' => $environment->id,
        'completion_id' => $completion->id, 'reservation_links_operation' => true], JSON_THROW_ON_ERROR);
    exit;
}

exit(2);
