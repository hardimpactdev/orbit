<?php
declare(strict_types=1);

use App\Domain\Gateway\GatewayServingHost;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;
switch ($action) {
case 'seed':
    foreach (['gateway', 'due', 'absent'] as $index => $name) {
        $pin = explode(' ', trim(file_get_contents("$base/$name.pub")));
        $ip = '192.0.2.'.($index + 1);
        $node = Node::withoutEvents(static fn () => Node::query()->create([
            'id' => $index + 1, 'name' => $name, 'wireguard_ip' => $ip, 'public_ssh_host' => $ip,
            'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
            'reboot_hold' => $index > 0, 'ssh_host_key_type' => $pin[0], 'ssh_host_key' => $pin[1],
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
        ]));
        if ($index === 0) {
            foreach (['vpn', 'gateway', 'swamp'] as $role) { $node->roles()->create(['role' => $role, 'status' => 'active']); }
            app(GatewayServingHost::class)->remember($node);
        }
    }
    break;
case 'bus':
    file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));
    break;
case 'ready':
    $bus = app(EngineBus::class);
    $reads = ['machine.boot.read', 'machine.kernel.read', 'file.stat', 'systemd.unit.failed_list'];
    foreach ([2,3] as $node) {
        $bus->ensureNode($node);
        $deadline = hrtime(true) + 10_000_000_000;
        do {
            if (array_diff($reads, $bus->nodeActions($node)) === [] && array_diff($reads, $bus->nodeTargetActions($node)) === []) {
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
    $operation = App\Models\Operation::query()->where('kind', 'fleet.reboot')->sole();
    echo json_encode(['id' => $operation->id, 'owner' => $operation->state['engine']['owner'] ?? 'php',
        'run_id' => $operation->state['swamp_run_id'] ?? null, 'observations' => $operation->state['engine']['reboot_observations'] ?? [],
        'holds' => Node::query()->whereIn('id', [2,3])->where('reboot_hold', true)->count(),
    ], JSON_THROW_ON_ERROR);
    break;
}
