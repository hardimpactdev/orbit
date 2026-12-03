<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\ContainerServer;
use App\Models\Instance;
use App\Models\Node;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\AiRouter\Actions\AdmitAiRouterTaskGuardAction;
use Orbit\Extensions\AiRouter\Domain\AiRouterSecrets;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;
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

if ($action === 'router-config') {
    $address = trim(file_get_contents($base.'/router-address') ?: '');
    [$hostType, $hostKey] = explode(' ', trim(file_get_contents($base.'/router-host.pub') ?: ''), 3);
    if (! preg_match('/\A10\.231\.251\.2\z/', $address) || $hostType !== 'ssh-ed25519'
        || Node::query()->count() !== 3 || Node::query()->where('wireguard_ip', $address)->exists()) {
        exit(2);
    }
    $router = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'finalize-proof-router', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_key_type' => $hostType, 'ssh_host_key' => $hostKey,
    ]));
    $origin = 'http://127.0.0.1:8317';
    $management = bin2hex(random_bytes(32));
    app(ExtensionStore::class)->set('ai-router', true);
    app(AiRouterState::class)->enable($router->id, 'fixture-no-collector', $origin, $management, bin2hex(random_bytes(32)), bin2hex(random_bytes(32)));
    echo json_encode([
        'config-version' => 8,
        'server' => ['host' => '127.0.0.1', 'port' => 8317],
        'oauth' => ['auth-dir' => '/var/lib/finalize-proof-router'],
        'management' => ['allow-remote' => false, 'secret-key' => $management, 'disable-control-panel' => true],
        'access' => ['api-keys' => [app(AiRouterSecrets::class)->anchor($origin)]],
    ], JSON_THROW_ON_ERROR);
    exit;
}

if ($action === 'guard-apply') {
    echo app(AdmitAiRouterTaskGuardAction::class)->execute(triggeredBy: 'finalize-fixture')->id;
    exit;
}

if ($action === 'guard-debug') {
    $operation = Operation::query()->findOrFail((int) ($argv[3] ?? 0));
    $router = Node::query()->where('name', 'finalize-proof-router')->sole();
    if ($operation->kind !== 'ai_router.task_guard' || $operation->node_id !== $router->id
        || $operation->status->value !== 'failed') {
        exit(2);
    }
    $run = $base.'/guard-debug';
    umask(0077);
    mkdir($run, 0700);
    file_put_contents($run.'/intent.json', json_encode($operation->input['intent'], JSON_THROW_ON_ERROR));
    $source = $base.'/source/swamp/ansible';
    $origin = (string) app(AiRouterState::class)->routerUrl();
    $secrets = app(AiRouterSecrets::class);
    $process = proc_open(['/usr/bin/timeout', '-k', '2', '45', '/opt/orbit/ansible/venv/bin/ansible-playbook',
        '-i', 'localhost,', '--tags', 'apply', $source.'/ai-router-task-guard.yml'],
        [['file', '/dev/null', 'r'], ['file', $run.'/ansible.log', 'w'], ['redirect', 1]], $pipes, $run, [
            'HOME' => '/home/orbit', 'PATH' => '/usr/bin:/bin', 'ORBIT_RUN' => $run,
            'ORBIT_TASK_KEY' => $secrets->task(), 'ORBIT_ANCHOR_KEY' => $secrets->anchor($origin),
            'ANSIBLE_CONFIG' => $source.'/ansible.cfg', 'ANSIBLE_FORCE_COLOR' => '0',
            'ANSIBLE_LOCAL_TEMP' => $run.'/temp',
            'ANSIBLE_SSH_ARGS' => '-o ControlMaster=no -o IdentitiesOnly=yes -o GlobalKnownHostsFile=/dev/null -o UserKnownHostsFile='.$run.'/known_hosts',
        ]);
    if (! is_resource($process)) {
        exit(2);
    }
    $status = proc_close($process);
    $log = file_get_contents($run.'/ansible.log') ?: '';
    preg_match_all('/^TASK \[([A-Za-z0-9 _-]{1,80})\]/m', $log, $tasks);
    echo json_encode(['guard_playbook_diagnostic_exit' => $status, 'last_task' => end($tasks[1]) ?: null,
        'diagnostics' => array_values(array_filter(['UNREACHABLE', 'Permission denied', 'Host key verification failed',
            'Connection refused', 'Operation not permitted', 'No such file or directory', 'Invalid value',
            'unrecognized directive', 'failed to validate', 'Timeout when waiting', 'ERROR', 'no action detected',
            'unhandled exception', 'validate command failed', 'argparse', 'configuration file'], static fn (string $term): bool => stripos($log, $term) !== false))], JSON_THROW_ON_ERROR)."\n";
    exit;
}

if ($action === 'guard-ready') {
    $router = Node::query()->where('name', 'finalize-proof-router')->sole();
    $operation = Operation::query()->findOrFail((int) ($argv[3] ?? 0));
    if ($operation->kind !== 'ai_router.task_guard' || $operation->node_id !== $router->id
        || $operation->status->value !== 'succeeded' || ! app(AiRouterTaskGuard::class)->applied($router)) {
        exit(2);
    }
    echo json_encode(['guard_applied' => true, 'guard_run' => $operation->state['swamp_run_id'] ?? null], JSON_THROW_ON_ERROR);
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
        || $instance->branch !== 'finalize-proof' || $completion->status->value !== 'queued'
        || ($operation->result['reloaded'] ?? null) !== true) {
        exit(2);
    }
    $rust = RustReceiptPlan::owns($operation);
    $expectedRust = is_file($base.'/finalize-rust');
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get();
    if ($rust !== $expectedRust || ($rust && (
        $steps->where('name', 'rename-branch')->where('status', 'done')->where('sends', 1)->count() !== 1
        || $steps->where('name', 'signal-reload')->where('status', 'done')->where('sends', 1)->count() !== 1
        || $steps->where('name', 'verify-reload')->where('status', 'done')->where('sends', '>=', 1)->count() !== 1
        || $steps->where('name', 'restart')->where('status', 'skipped')->where('sends', 0)->count() !== 1
        || $steps->where('name', 'verify-restart')->where('status', 'skipped')->where('sends', 0)->count() !== 1
        || $steps->where('status', 'done')->contains(static fn (OperationEngineStep $row): bool => $row->name !== 'verify-reload' && $row->sends !== 1)
    ))) {
        exit(2);
    }
    echo json_encode(['instance_id' => $instance->id, 'environment' => $environment->id, 'owner' => $rust ? 'rust' : 'php',
        'completion_id' => $completion->id, 'completion_ready' => true, 'reservation_links_operation' => true,
        'label_live_reloaded' => true, 'succeeded' => true, 'http_status' => 202,
        'recorded_steps' => $steps->where('status', 'done')->count()], JSON_THROW_ON_ERROR);
    exit;
}

exit(2);
