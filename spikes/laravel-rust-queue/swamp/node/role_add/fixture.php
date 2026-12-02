<?php

declare(strict_types=1);

use App\Actions\Nodes\RecordAgentClientsAction;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $action, $case] = $argv;
if ($action === 'seed') {
    $makeNode = static fn (string $name, string $address): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name, 'wireguard_ip' => $address, 'status' => 'active',
            'platform' => 'linux', 'architecture' => 'x86_64',
            'public_ssh_host' => $address, 'user' => 'orbit',
        ])
    );
    $caller = $makeNode('caller', '127.0.0.1');
    $node = $makeNode('target', '127.0.0.2');
    $neighbor = $makeNode('neighbor', '127.0.0.3');
    $caller->accessibleNodes()->attach($node->id);
    $neighbor->roles()->create(['role' => 'agent', 'status' => 'active']);
    app(RecordAgentClientsAction::class)->execute($neighbor, ['grok']);
    if ($case !== 'role_add') {
        $node->roles()->create(['role' => 'agent', 'status' => 'active']);
        app(RecordAgentClientsAction::class)->execute($node, ['claude']);
    }
    if ($case === 'role_remove') {
        $node->forceFill(['primary_agent' => true])->saveQuietly();
    }

    exit;
}

$observe = static function (string $name): array {
    $node = Node::query()->where('name', $name)->sole();
    $setting = app(SettingRepository::class)->get(new SettingScope(SettingScopeType::Node, $node->id), 'agent.clients');
    $assignment = $node->roles()->where('role', 'agent')->first();

    return [
        'id' => $node->id,
        'assignment' => $assignment === null ? null : ['id' => $assignment->id, 'status' => $assignment->status->value],
        'clients' => $setting === null ? null : json_decode($setting, true, flags: JSON_THROW_ON_ERROR),
        'primary_agent' => $node->primary_agent,
    ];
};

if (getenv('PROOF_OWNER') === 'rust' && $case !== 'role_converge') {
    try {
        app(RustFirewallNotices::class)->relay();
    } catch (Throwable $exception) {
        fwrite(STDERR, $exception::class.': '.$exception->getMessage().PHP_EOL);
        exit(1);
    }
}

echo json_encode([
    'target' => $observe('target'),
    'neighbor' => $observe('neighbor'),
    'operations' => Operation::query()->orderBy('id')->get()->map(static fn (Operation $operation): array => [
        'id' => $operation->id,
        'kind' => $operation->kind,
        'status' => $operation->status->value,
        'result' => $operation->result,
        'fingerprint' => $operation->idempotency_fingerprint,
        'lock_key' => $operation->lock_key,
        'operation_version' => $operation->operation_version,
        'native_run' => isset($operation->state['swamp_run_id']),
    ])->all(),
    'jobs' => DB::table('jobs')->count(),
    'engine_steps' => DB::table('operation_engine_steps')->count(),
], JSON_THROW_ON_ERROR);
