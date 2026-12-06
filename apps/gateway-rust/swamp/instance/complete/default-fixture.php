<?php

declare(strict_types=1);

use App\Jobs\Operations\ReconcileSwampOperations;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Swamp\SwampCaller;
use App\Infrastructure\Swamp\SwampConnection;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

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

if ($action === 'seed') {
    [$hostType, $hostKey] = explode(' ', trim(file_get_contents($base.'/host.pub')), 3);
    $target = (int) trim(file_get_contents($base.'/high-id'));
    if ($hostType !== 'ssh-ed25519' || $target < 1100000000 || $target > 1636870910 || DB::table('nodes')->exists()) {
        exit(2);
    }

    foreach ([[1, 'gateway', '127.0.0.1'], [2, 'app-dev', '127.0.0.2']] as [$id, $role, $address]) {
        DB::table('nodes')->insert(['id' => $id, 'name' => 'complete-proof-'.$role, 'status' => 'active',
            'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'user' => 'orbit', 'ssh_host_key_type' => $hostType, 'ssh_host_key' => $hostKey,
            'instance_bridge' => $id === 2 ? '10.253.1.0/24' : null,
            'settings' => json_encode(['apps' => ['path' => '/home/orbit/apps']], JSON_THROW_ON_ERROR)]);
        DB::table('node_roles')->insert(['node_id' => $id, 'role' => $role, 'status' => 'active']);
    }
    DB::table('node_roles')->insert(['node_id' => 1, 'role' => 'swamp', 'status' => 'active']);
    Node::query()->findOrFail(2)->accessibleNodes()->syncWithoutDetaching([2]);

    // The existing app-dev guest uses the first bridge address. Record that allocation in the fixture DB only.
    DB::table('projects')->insert(['id' => 1, 'name' => 'Occupied bridge address', 'slug' => 'occupied-address',
        'code' => 'OCC', 'type' => 'generic']);
    DB::table('instances')->insert(['id' => 2, 'project_id' => 1, 'node_id' => 2, 'name' => 'occupied-address',
        'status' => 'active', 'checkout_path' => '/unavailable']);
    DB::table('instance_runtimes')->insert(['instance_id' => 2, 'node_id' => 2, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-2', 'bridge_address' => '10.253.1.2', 'power_state' => 'running',
        'runtime_version' => 'occupied', 'agent_version' => 'occupied']);
    DB::table('sqlite_sequence')->where('name', 'instances')->update(['seq' => $target - 1]);
    exit;
}

if ($action === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    exit;
}

if ($action === 'state') {
    $operation = Operation::query()->findOrFail((int) $argv[3]);
    echo json_encode(['status' => $operation->status->value, 'error_code' => $operation->error_code,
        'run_id' => $operation->state['swamp_run_id'] ?? null, 'failed_step' => $operation->failed_step], JSON_THROW_ON_ERROR);
    exit;
}

if ($action === 'bus-keys') {
    $keys = sodium_crypto_sign_keypair();
    file_put_contents($base.'/signing', base64_encode(sodium_crypto_sign_secretkey($keys)));
    file_put_contents($base.'/signing.pub', base64_encode(sodium_crypto_sign_publickey($keys))."\n");
    file_put_contents($base.'/nats-seed', NatsCredentials::newSeed());
    exit;
}

if ($action === 'bus-config') {
    $config = GatewayBus::config();
    if ($config === null) {
        exit(3);
    }
    file_put_contents($base.'/nats.conf', "http: 127.0.0.1:8222\n".str_replace('/var/lib/nats', $base.'/jetstream', $config));
    file_put_contents($base.'/nats-worker', GatewayBus::gatewaySeed());
    exit;
}

if ($action === 'capabilities') {
    $required = ['instance.clone', 'instance.fetch_branch', 'instance.prepare', 'instance.start',
        'instance.checkout', 'instance.t3', 'instance.stop'];
    $missing = array_diff($required, app(EngineBus::class)->nodeActions(2));
    if ($missing !== []) {
        fwrite(STDERR, 'Fixture executor is missing: '.implode(', ', $missing)."\n");
        exit(3);
    }
    exit;
}

if (in_array($action, ['queued-completion', 'cancelled-completion', 'composed-ready', 'composed-outcome'], true)) {
    $admission = json_decode(file_get_contents($base.'/admitted.json'), true, flags: JSON_THROW_ON_ERROR);
    $cloneId = (int) $admission['default_instance_id'] + 1;
    $create = Operation::query()->findOrFail((int) $argv[3]);
    $childId = $create->result['completion_operation_id'] ?? null;
    $clone = Instance::query()->with('runtime')->findOrFail($cloneId);
    $runtime = $clone->runtime;
    $composed = str_starts_with($action, 'composed-');
    $settled = $action === 'composed-outcome';
    $composedRust = $composed && is_file($base.'/composed-rust');
    $composedRuntime = $composed && is_file($base.'/composed-runtime');
    $composedFailure = $composed && is_file($base.'/composed-failure');
    $composedCrashLoop = $composedFailure && is_file($base.'/composed-crashloop');
    $terminal = $composedFailure ? 'failed' : 'succeeded';
    $cloneStates = $settled ? [$composedFailure ? 'source_resolved' : 'active'] : ($composedRust ? ['source_resolved', 'active'] : ['source_resolved']);
    if ($create->kind !== 'instance.create' || $create->status->value !== 'succeeded'
        || $create->target_id !== $cloneId || (! $composed && ($create->result['services'] ?? null) !== 'seed')
        || ! is_int($childId) || ! in_array($clone->status->value, $cloneStates, true)
        || $runtime === null || $runtime->clone_source_instance_id !== $admission['default_instance_id']
        || $runtime->power_state->value !== 'running' || $runtime->incus_project !== 'orbit-instances'
        || $runtime->t3_port === null || $runtime->fleet_start_pending) {
        fwrite(STDERR, "Complete fixture placement-refused\n");
        exit(3);
    }

    $child = Operation::query()->findOrFail($childId);
    $queued = in_array($action, ['queued-completion', 'composed-ready'], true);
    $rustPlan = data_get($child->state, 'engine.receipt_plan.kind') === 'instance.complete'
        && data_get($child->state, 'engine.owner') === 'rust';
    $steps = DB::table('operation_engine_steps')->where('operation_id', $childId)->orderBy('id')->get();
    $status = $child->status->value;
    $statusAllowed = $composedRust && $queued
        ? in_array($status, ['queued', 'running', $terminal], true)
        : $status === ($settled ? $terminal : ($queued ? 'queued' : 'cancelled'));
    $expectLock = in_array($status, ['queued', 'running'], true) ? 'instance:'.$cloneId : null;
    if ($child->kind !== 'instance.complete' || $child->target_id !== $cloneId
        || $child->node_id !== $create->node_id || ($child->input['create_operation_id'] ?? null) !== $create->id
        || ! $statusAllowed || $child->lock_key !== $expectLock || $composedRust !== $rustPlan
        || (! $composedRust && ((! $settled && ($child->state['swamp_run_id'] ?? null) !== null) || $steps->isNotEmpty()))) {
        $safe = static fn (mixed $value): ?string => is_string($value) && preg_match('/\A[a-z0-9._-]{1,120}\z/', $value) === 1 ? $value : null;
        $failure = $steps->first(static fn (object $step): bool => $step->status === 'failed');
        fwrite(STDERR, json_encode([
            'completion_status' => $safe($status),
            'owner' => $safe(data_get($child->state, 'engine.owner')),
            'plan' => $safe(data_get($child->state, 'engine.receipt_plan.kind')),
            'started' => $child->started_at !== null,
            'start_pending' => data_get($child->state, 'engine.start_pending') === true,
            'steps' => $steps->count(),
            'current_step' => $safe($child->current_step),
            'failed_step' => $safe($failure?->name),
            'executor_error' => $safe($failure?->error_code),
            'completion_error' => $safe($child->error_code),
        ], JSON_THROW_ON_ERROR)."\n");
        exit(3);
    }
    if ($composed) {
        $members = $child->input['direct_provisioning']['container']['processes'] ?? [];
        $member = $members[0] ?? [];
        $unit = $member['name'] ?? '';
        $id = $member['id'] ?? null;
        $process = is_int($id) ? Process::query()->find($id) : null;
        if (count($members) !== 1 || ! is_string($unit) || preg_match('/\Aorbit-process-[a-zA-Z0-9._-]+[.]service\z/', $unit) !== 1
            || $process?->owner_id !== $cloneId || $process->desired_state->value !== 'running'
            || ! is_string($member['content'] ?? null) || ! str_contains($member['content'], $composedRuntime ? '/opt/orbit-runtime/current/bin/node' : '/usr/bin/sleep')
            || ($settled && (! $composedFailure && ($process->status->value !== 'active' || $clone->first_setup_pending
                || ($child->result['ready'] ?? false) !== true)
                || ($composedRust ? ($child->state['swamp_run_id'] ?? null) !== 'engine-'.$childId
                    : preg_match('/\A[a-f0-9-]{36}\z/', (string) ($child->state['swamp_run_id'] ?? '')) !== 1)))) {
            fwrite(STDERR, "Complete fixture member-refused\n");
            exit(3);
        }
        $signed = $steps->filter(static fn (object $step): bool => $step->first_order_expires_ms !== null);
        $required = ['write-unit', 'reload-manager', 'start-unit'];
        if ($composedRuntime) {
            $required = [...$required, 'store-publish', 'store-retire-stage', 'node-install'];
        }
        $failure = $child->result['process_failure'] ?? [];
        if ($settled && $composedFailure && ($child->error_code !== 'instance.container_process_inactive'
            || ($child->result['failed_step'] ?? null) !== 'check' || ($child->result['ready'] ?? null) !== false
            || ($failure['process_id'] ?? null) !== $id || ($failure['unit'] ?? null) !== $unit
            || ($composedCrashLoop
                // check-unit saw the unit run; check-unit-stable saw systemd restart it since.
                ? ! is_int($failure['NRestarts'] ?? null) || $failure['NRestarts'] < 1
                : ($failure['ExecMainStatus'] ?? null) !== 42 || ($failure['Result'] ?? null) !== 'exit-code'
                    || ! is_int($failure['NRestarts'] ?? null))
            || $process->status->value !== 'failed'
            || data_get($child->result, 'recovery.retry.requires') !== 'project_process_definition')) {
            fwrite(STDERR, "Complete fixture member-refused\n");
            exit(3);
        }
        if ($composedRust && $settled && ! $composedFailure && ($steps->contains(static fn (object $step): bool => $step->status !== 'done')
            || array_diff($required, $signed->pluck('name')->all()) !== []
            || data_get($child->state, 'engine.receipt_outcome.status') !== 'succeeded')) {
            fwrite(STDERR, "Complete fixture runtime-refused\n");
            exit(3);
        }
        if ($composedRust && $settled && $composedFailure
            && ($steps->firstWhere('name', 'check-unit')?->status !== 'done'
                || ($composedCrashLoop && ($steps->firstWhere('name', 'check-unit')?->output !== '0'
                    || $steps->firstWhere('name', 'check-unit-stable')?->status !== 'done'
                    || data_get($child->state, 'engine.receipt_outcome.failed_step') !== 'check-unit-stable'))
                || data_get($child->state, 'engine.receipt_outcome.process_failure') !== $failure)) {
            fwrite(STDERR, "Complete fixture runtime-refused\n");
            exit(3);
        }
        $chosen = $steps->firstWhere('name', 'node-select');
        $selected = $chosen === null || ! is_string($chosen->output) ? null : json_decode($chosen->output, true);
        $install = $steps->firstWhere('name', 'node-install');
        $installed = $install === null || ! is_string($install->output) ? null : json_decode($install->output, true);
        if ($composedRuntime && $composedRust && $settled
            && ($selected !== trim(file_get_contents($base.'/node-version')) || ! in_array($installed, [0, 1], true)
                || (is_file($base.'/composed-runtime-fetch') && $installed !== 1))) {
            fwrite(STDERR, "Complete fixture runtime-refused\n");
            exit(3);
        }
        echo json_encode(['clone_id' => $cloneId, 'completion_id' => $childId, 'unit' => $unit,
            'unit_sha256' => hash('sha256', $member['content']), 'run_id' => $child->state['swamp_run_id'] ?? null,
            'owner' => $composedRust ? 'rust' : 'php', 'engine_steps' => $steps->count(), 'signed_steps' => $signed->count(),
            'create_handover' => true, 'ready' => $settled && ! $composedFailure, 'instance_active' => $settled && ! $composedFailure,
            'captured_member_projected' => $settled,
            ...($composedFailure && $settled ? ['captured_failure' => true, 'source_resolved' => true,
                'requires_definition_change' => true, 'process_failure' => $failure] : []), 'used_signed_services' => $composedRust && $settled,
            ...($composedRuntime && $composedRust && $settled
                ? ['node_version' => $selected, 'converted_store' => true, 'node_install_changes' => $installed] : [])],
            JSON_THROW_ON_ERROR);
        exit;
    }
    echo json_encode(['clone_id' => $cloneId, 'completion_id' => $childId, 't3_port' => $runtime->t3_port], JSON_THROW_ON_ERROR);
    exit;
}

if ($action === 'retry-outcome') {
    $retry = Operation::query()->findOrFail((int) $argv[3]);
    $original = Operation::query()->findOrFail((int) $argv[4]);
    $instance = Instance::query()->with('runtime')->findOrFail($original->target_id);
    if ($retry->kind !== 'instance.complete' || $retry->target_id !== $instance->id
        || ($retry->input['create_operation_id'] ?? null) !== $original->id
        || $retry->status->value !== 'succeeded' || $retry->triggered_by !== 'node:2'
        || ($retry->state['swamp_run_id'] ?? null) !== 'engine-'.$retry->id
        || $retry->result !== ['instance_id' => $instance->id, 'ready' => true]
        || $retry->lock_key !== null || $instance->status->value !== 'active'
        || $instance->first_setup_pending || $instance->runtime?->fleet_start_pending !== false
        || DB::table('operation_engine_steps')->where('operation_id', $retry->id)->exists()) {
        exit(3);
    }

    $connection = app(SwampConnection::class);
    $endpoint = new WebSocketEndpoint('127.0.0.1', 443, 'swamp.orbit', '/', $base.'/ca.pem', trim(file_get_contents($base.'/api-token')));
    $socket = $connection->socket($endpoint, 10, app(WebSocketClient::class), SwampCaller::Reconcile);
    $id = bin2hex(random_bytes(16));
    $type = 'workflow.run.search';
    $socket->send(['type' => $type, 'id' => $id,
        'payload' => ['inputs' => ['operation_id' => (string) $retry->id], 'limit' => 1]]);
    $deadline = microtime(true) + 10;
    $sawEmpty = false;
    while ($socket->isConnected() && microtime(true) < $deadline) {
        foreach ($socket->receive(1) as $message) {
            if (($message['id'] ?? null) !== $id) {
                continue;
            }
            $payload = $message['payload'] ?? [];
            $sawEmpty = ($message['type'] ?? null) === $type && ($payload['data']['results'] ?? null) === []
                && ($payload['total'] ?? $payload['data']['total'] ?? null) === 0;
            break 2;
        }
    }
    $connection->release();
    if (! $sawEmpty) {
        exit(3);
    }
    echo json_encode(['status' => 'succeeded', 'engine_bound' => true, 'zero_engine_steps' => true,
        'same_create' => true, 'instance_active' => true, 'first_setup_cleared' => true,
        'ready' => true, 'zero_product_swamp_calls' => true,
        'owner' => $retry->state['engine']['owner'] ?? 'php'], JSON_THROW_ON_ERROR);
    exit;
}

exit(2);
