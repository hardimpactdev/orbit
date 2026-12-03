<?php

declare(strict_types=1);

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\InstanceImage;
use App\Domain\Instances\NestedFleetClubKey;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\Power\InstanceStart;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
(require 'bootstrap/app.php')->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($phase): never {
    $message = $failure->getMessage();
    fwrite(STDERR, sprintf("worker fixture %s line %d %s\n", $phase, $failure->getLine(),
        preg_match('/\A[a-z_.]+\z/', $message) === 1 ? $message : 'fixture_exception'));
    exit(1);
});


function fact(bool $ok, string $check): void
{
    if (! $ok) {
        throw new RuntimeException($check);
    }
}

fact(DB::connection()->getDatabaseName() === $base.'/gateway.sqlite', 'private_database');
$guest = json_decode(file_get_contents($base.'/guest.json'), true, flags: JSON_THROW_ON_ERROR);
$id = (int) substr($guest['name'], strlen('instance-'));
$node = 7;

if ($phase === 'seed') {
    foreach ([1 => ['10.45.0.1', 'gateway'], 7 => ['10.45.0.2', 'app-dev']] as $idNode => [$ip, $role]) {
        $row = Node::withoutEvents(fn () => Node::query()->forceCreate([
            'id' => $idNode, 'name' => 'proof-'.$role, 'user' => 'orbit', 'status' => 'active',
            'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'platform' => 'linux', 'architecture' => 'x86_64',
        ]));
        $row->roles()->create(['role' => $role, 'status' => 'active']);
    }
    $project = Project::withoutEvents(fn () => Project::query()->forceCreate([
        'name' => 'Start proof', 'slug' => 'start-proof', 'code' => 'STP', 'type' => 'node-package',
        'repository_url' => 'https://example.invalid/start.git', 'default_branch' => 'main', 'root' => '.',
        'is_laravel' => false, 'source_facts_captured_at' => now(),
    ]));
    Instance::withoutEvents(fn () => Instance::query()->forceCreate([
        'id' => $id, 'project_id' => $project->id, 'node_id' => $node, 'name' => 'start-proof',
        'status' => 'active', 'provisioning_step' => 'active', 'branch' => 'main',
        'checkout_path' => '/srv/workspace', 'root' => '.', 'source_is_laravel' => false,
    ]));
    $signing = sodium_crypto_sign_keypair();
    file_put_contents($base.'/keys/nats', NatsCredentials::newSeed());
    file_put_contents($base.'/keys/signing', base64_encode(sodium_crypto_sign_secretkey($signing)));
    file_put_contents($base.'/keys/executor.pub', base64_encode(sodium_crypto_sign_publickey($signing))."\n");

    return;
}

if ($phase === 'nats') {
    $config = GatewayBus::config() ?? throw new RuntimeException('fixture_nats');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));
    file_put_contents($base.'/keys/worker', GatewayBus::gatewaySeed());

    return;
}

if ($phase === 'ready') {
    $actions = app(MachineBus::class)->nodeActions($node);
    fact(in_array('nft.chain.read', $actions, true) && in_array('instance.club_key', $actions, true)
        && in_array('discard', $actions, true), 'executor_capabilities');

    return;
}

if ($phase === 'admit') {
    fact(! app(RustEngineWorker::class)->supportsLocalPlan('instance.start.r1'), 'production_start_gated');
    $club = NestedFleetClubKey::intent();
    $project = 'orbit-instances';
    $name = $guest['name'];
    $proxy = 'localhost,127.0.0.1,start-private.orbit';
    $drop = "[Service]\nExecStart=\nExecStart=/usr/bin/true\n";
    $container = [
        'project' => $project, 'name' => $name, 'network' => 'orbitinst0', 'root_disk_pool' => $project,
        'config' => [...array_filter($guest['expanded_config'], static fn ($key) => ! preg_match('/^(volatile|image|environment)\./', $key), ARRAY_FILTER_USE_KEY), 'boot.autostart' => 'false'],
        'allowed_devices' => $guest['expanded_devices'],
        'machine_name' => ['hostname' => 'start.proof', 'pretty' => 'start.proof'],
        'clone' => ['t3' => ['unit' => 't3.service']],
        'units' => [['name' => 't3.service']],
        'processes' => [['name' => 'orbit-process-881.service', 'desired' => 'running'], ['name' => 'orbit-process-882.service', 'desired' => 'running']],
        'php' => '/usr/bin/true', 'php_cli_ini' => "extension=/usr/lib/os-release\n",
        'private_names' => [['host' => '192.0.2.41', 'name' => 'start-private.orbit']],
        'proxy_environment' => ['NO_PROXY' => $proxy, 'no_proxy' => $proxy],
    ];
    $input = ['container' => $container, 'fleet' => ['guests' => ['gateway' => 'nested-gateway', 'app-dev' => 'nested-app-dev', 'app-prod' => 'nested-app-prod']],
        ExecutorPowerIntent::Managed => true, ExecutorPowerIntent::LifecyclePhase => 'boot',
        'asleep_marker' => '/var/lib/orbit-start-proof/'.basename($base).'/signed.asleep'];
    $key = app(MachineBus::class)->putContent($node, bin2hex(random_bytes(24)));
    DB::transaction(function () use ($id, $node, $input, $club, $project, $name, $drop, $key): void {
        $operation = app(StartOperationAction::class)->execute(
            InstanceStart::Kind, 'instance', $id, $node, $input, null, null,
            lockKey: OperationStore::lockKey('instance', $id), start: false,
        );
        app(RustReceiptPlan::class)->bind($operation, [], dynamic: true);
        $state = $operation->state;
        $state['engine']['receipt_plan']['intent'] = ['rust_start' => [
            'target' => (string) $id, 'club_target' => (string) $node, 'app_guard' => InstanceImage::NestedAppGuard,
            'bridge_admitted_at' => gmdate('Y-m-d\TH:i:s'),
            'club' => ['project' => $project, 'name' => $name, ...$club, 'key' => ['blob' => $key]],
            'drop_in' => ['path' => '/etc/systemd/system/t3.service.d/20-orbit-server.conf', 'mode' => '0644', 'content' => ['blob' => ['content' => $drop]]],
        ]];
        app(OperationStore::class)->change($operation, ['state' => $state]);
    });

    return;
}

$operation = Operation::query()->first();
if ($phase === 'terminal') {
    exit($operation?->status->terminal() === true ? 0 : 1);
}
$steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->orderBy('id')->get()->keyBy('name');
if ($phase === 'diagnostics') {
    echo json_encode(['status' => $operation->status->value, 'error_code' => $operation->error_code,
        'steps' => $steps->map(fn ($s) => [$s->status, $s->error_code])->all()], JSON_THROW_ON_ERROR), "\n";

    return;
}
fact($phase === 'observe' && RustReceiptPlan::owns($operation) && $operation->status->terminal(), 'bound_terminal');
$milestones = [
    'outer', 'pool', 'root-volume', 'discard', 'check-egress', 'set-hostname', 'server-drop-in', 'boot',
    'app-group-member', 'workspace-group-member', 'club-key', 'converge-php-link',
    'php-runtime', 'php-cli', 'php-active-services', 'php-unit-0', 'converge-private-names',
    'manager-proxy', 'login-proxy', 'manager-no-proxy-upper', 'manager-no-proxy-lower',
    'proxy-boot-time', 'restart-proxy-t3', 'remove-asleep-marker',
];
foreach ($milestones as $name) {
    fact($steps->get($name)?->status === 'done', str_replace('-', '_', $name));
}
$guard = $steps->first(fn ($step) => str_starts_with($step->name, 'app-guard-') && $step->status === 'done'
    && json_decode($step->output, true) === ['matched' => true]);
$web = $steps->first(fn ($step) => str_starts_with($step->name, 'boot-unit-0-') && $step->status === 'done'
    && data_get(json_decode($step->output, true), 'active_state') === 'active');
fact($guard !== null && $web !== null, 'guard_and_boot_readback');
$milestones[] = $guard->name;
$milestones[] = $web->name;
fact((int) $steps->get('php-unit-0')->output === 1 && (int) $steps->get('restart-proxy-t3')->output === 1, 'restart_changes');
$boundary = $steps->last();
fact($boundary->status === 'failed' && str_starts_with($boundary->name, 'inner-state-gateway-'), 'kept_fleet_boundary');
fact($operation->lock_key === null && $operation->status->value === 'failed', 'settled_boundary_failure');
echo json_encode([
    'scope' => 'Rust-worker NATS execution through the kept-fleet boundary',
    'operation_kind' => $operation->kind, 'operation_id' => $operation->id,
    'terminal_status' => $operation->status->value,
    'durable_orders' => $steps->whereNotNull('first_order_expires_ms')->count(),
    'successful_reads' => $steps->whereNull('first_order_expires_ms')->where('status', 'done')->count(),
    'last_successful_step' => 'remove-asleep-marker',
    'unavailable_step' => $boundary->name, 'milestones' => $milestones,
    'php_restart_changes' => (int) $steps->get('php-unit-0')->output,
    't3_restart_changes' => (int) $steps->get('restart-proxy-t3')->output,
    'production_start_gated' => true, 'fence_released' => true,
    'terminal_reason' => $operation->error_code,
], JSON_THROW_ON_ERROR), "\n";
