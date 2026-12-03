<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\GatewayReleases\GatewayReleaseRunProjection;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\GatewayRelease;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[, $action, $base] = $argv;
$read = static fn (string $file): string => trim(file_get_contents("$base/$file"));
$require = static function (bool $condition, string $check): void {
    if (! $condition) {
        throw new RuntimeException($check);
    }
};

switch ($action) {
    case 'seed':
        [$type, $key] = explode(' ', $read('host.pub'));
        $node = Node::withoutEvents(static fn () => Node::query()->create([
            'id' => 1,
            'name' => 'gateway',
            'wireguard_ip' => '192.0.2.1',
            'public_ssh_host' => '192.0.2.1',
            'status' => 'active',
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'user' => 'orbit',
            'ssh_host_key_type' => $type,
            'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '='),
        ]));
        foreach (['vpn', 'gateway', 'swamp'] as $role) {
            $node->roles()->create(['role' => $role, 'status' => 'active']);
        }
        app(GatewayServingHost::class)->remember($node);
        $live = $read('live');
        GatewayRelease::query()->create([
            'sha' => $live, 'release_id' => substr($live, 0, 12), 'trigger' => 'auto', 'outcome' => 'verified',
            'phases' => ['verify' => ['version' => $live]], 'duration_ms' => 0,
        ]);
        break;
    case 'bus':
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));
        break;
    case 'ready':
        $bus = app(EngineBus::class);
        $bus->ensureNode(1);
        $actions = ['file.read', 'incus.instance.read', 'git.blob.read', 'http.probe'];
        $deadline = hrtime(true) + 35_000_000_000;
        do {
            if (array_diff($actions, $bus->nodeActions(1)) === [] && array_diff($actions, $bus->nodeTargetActions(1)) === []) {
                exit(0);
            }
            usleep(200_000);
        } while (hrtime(true) < $deadline);
        throw new RuntimeException('retained executor capabilities unavailable');
    case 'reconcile':
        $app->call([new ReconcileSwampOperations, 'handle']);
        break;
    case 'migrations':
        echo json_encode(DB::table('migrations')->orderBy('id')->get(), JSON_THROW_ON_ERROR);
        break;
    case 'inspect':
        $operation = Operation::query()->sole();
        $id = (int) $read('operation');
        $record = (int) $read('record');
        $rust = $read('owner') === 'rust';
        $require($operation->kind === 'gateway.release' && $operation->id === $id && (int) $operation->target_id === $record, 'operation identity');
        $require(($operation->input['retained'] ?? false) === true && ! isset($operation->input['web']) && ! isset($operation->input['manifest']), 'retained intent');
        $prior = GatewayRelease::query()->where('id', '!=', $record)->sole();
        $require($prior->sha === $read('live') && $prior->outcome === 'verified', 'serving release record');
        $steps = OperationEngineStep::query()->where('operation_id', $id)->get();
        $native = $operation->state['swamp_run_id'] ?? null;
        if ($rust) {
            $engine = $operation->state['engine'] ?? [];
            $require(($engine['owner'] ?? null) === 'rust' && $native === EngineRun::runIdOf($id), 'Rust owner');
            $require(($engine['receipt_outcome']['retained_refusal'] ?? null) === true, 'signed refusal evidence');
            $expected = [
                'lease', 'inventory', 'journal-operation', 'journal-operation.next', 'journal-rollback',
                'journal-rollback.next', 'journal-prep-owed', 'journal-reconcile', 'journal-publication', 'old',
                'live', 'preparation', 'controller', 'activation-workflow-0', 'activation-workflow-4096',
                'activation-workflow-8192', 'activation-workflow-12288', 'public-up', 'public-status',
                'inventory-final', 'lease-final',
            ];
            $require($steps->pluck('name')->sort()->values()->all() === collect($expected)->sort()->values()->all(), 'receipt plan steps');
            $require($steps->every(static fn ($step): bool => (int) $step->node_id === 1 && $step->status === 'done'
                && $step->first_sent_ms !== null && $step->sends > 0 && in_array($step->action, ['file.read', 'incus.instance.read', 'git.blob.read', 'http.probe'], true)), 'retained read receipts');
        } else {
            $require(app(GatewayReleaseRunProjection::class)->workflowInput($operation)['execution_secrets'] === [], 'stock has no GitHub token input');
            $require(is_string($native) && preg_match('/^[a-f0-9-]{36}$/D', $native) === 1 && $steps->isEmpty(), 'stock Swamp owner');
        }
        $evidence = json_encode(['operation_id' => $id, 'release_record_id' => $record, 'product_run_id' => $native], JSON_THROW_ON_ERROR);
        $require(file_put_contents("$base/audit.json", $evidence) === strlen($evidence), 'proof audit write');
        break;
    default:
        exit(2);
}
