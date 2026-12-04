<?php

declare(strict_types=1);

use App\Domain\Clusters\ClusterState;
use App\Domain\Engine\NodeBusAccess;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\AppDev\PrivateDnsListenerRelease;
use App\Infrastructure\AppDev\PrivateDnsListenerUnitRenderer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Cluster;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[, $action, $base] = $argv;

if ($action === 'reconcile') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    exit;
}
if ($action === 'bus') {
    file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));
    file_put_contents("$base/bus-guard.nft", NodeBusAccess::guard());
    file_put_contents("$base/nats.json", json_encode(['url' => NodeBusAccess::url()], JSON_THROW_ON_ERROR));
    exit;
}
if ($action === 'ensure-consumers') {
    for ($node = 2; $node <= 4; $node++) {
        $app->make(EngineBus::class)->ensureNode($node);
    }
    exit;
}

if ($action === 'wait-for-executors') {
    $bus = $app->make(EngineBus::class);
    $deadline = hrtime(true) + 15_000_000_000;
    do {
        $ready = true;
        for ($node = 2; $node <= 4; $node++) {
            $ready = $bus->supportsNodePlan($node, ['file.read'], ['file.read_content']) && $ready;
        }
        if ($ready) {
            exit;
        }
        usleep(200_000);
    } while (hrtime(true) < $deadline);
    throw new RuntimeException('Fixture executors have not reported their capabilities.');
}

$app->make(VpnSettings::class)->configure('10.77.0.0/24');
$cluster = Cluster::query()->create(['name' => 'edge', 'tld' => 'edge.orbit']);
$cluster->forceFill(['state' => ClusterState::Active])->saveQuietly();
foreach (['gateway', 'edge-source', 'edge-target', 'dns'] as $index => $name) {
    $id = $index + 1;
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'wireguard_ip' => "10.77.0.$id", 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'public_ssh_host' => "10.77.0.$id", 'user' => 'orbit',
        'cluster_id' => in_array($id, [2, 3], true) ? $cluster->id : null,
    ]));
    if ($id !== 1) {
        [$type, $key] = explode(' ', trim(file_get_contents("$base/node-$id.pub")));
        $node->forceFill([
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '='),
        ])->saveQuietly();
    }
    $roles = match ($id) {
        1 => ['gateway', 'swamp'],
        2 => ['ingress'],
        4 => ['vpn'],
        default => [],
    };
    foreach ($roles as $role) {
        $node->roles()->create(['role' => $role, 'status' => 'active', 'cluster_id' => $node->cluster_id]);
    }
}
$dns = $app->make(NativeRoutePublicationInput::class)->dns(Node::findOrFail(4));
file_put_contents("$base/records", $dns['records']);
file_put_contents("$base/catalog", $dns['catalog']);
$release = "$base/dns-release";
foreach (PrivateDnsListenerRelease::fromGateway()->files() as $path => $content) {
    $file = "$release/$path";
    if (! is_dir(dirname($file))) {
        mkdir(dirname($file), 0700, true);
    }
    file_put_contents($file, $content);
}
$units = new PrivateDnsListenerUnitRenderer;
file_put_contents("$base/orbit-private-dns.service", $units->render(PHP_BINARY, $release, '10.77.0.4', 53,
    '/var/lib/orbit/private-dns/catalog.json', '127.0.0.55:53'));
file_put_contents("$base/orbit-private-dns.socket", $units->renderSocket('10.77.0.4', 53));
