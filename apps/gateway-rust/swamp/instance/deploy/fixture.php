<?php

declare(strict_types=1);

use App\Domain\Instances\Deployment\RustHostDeploy;
use App\Domain\Projects\DevelopmentDeployStep;
use App\Domain\Projects\ProjectDevelopmentDeployStepStore;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($phase): never {
    $message = $failure->getMessage();
    $check = preg_match('/\A[a-z_]+\z/', $message) === 1 ? $message : 'fixture_exception';
    fwrite(STDERR, "deploy fixture {$phase}: {$check}\n");
    exit(1);
});

function fact(bool $ok, string $check): void
{
    if (! $ok) {
        throw new RuntimeException($check);
    }
}

fact(DB::connection()->getDatabaseName() === $base.'/gateway.sqlite', 'private_database');
$checkout = json_decode(file_get_contents($base.'/checkout.json'), true, flags: JSON_THROW_ON_ERROR);
$owner = trim(file_get_contents($base.'/owner'));
if ($phase === 'seed') {
    [$type, $key] = explode(' ', trim(file_get_contents($base.'/keys/node-host.pub')));
    $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '=');
    $createNode = static fn (int $id, string $name, string $ip): Node => Node::withoutEvents(static fn () => Node::query()->forceCreate([
        'id' => $id, 'name' => $name, 'user' => 'orbit', 'status' => 'active', 'wireguard_ip' => $ip,
        'public_ssh_host' => $ip, 'platform' => 'linux', 'architecture' => 'x86_64',
        'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
    ]));
    $gateway = $createNode(1, 'fixture-gateway', '10.45.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = $createNode(2, 'fixture-app-dev', '10.45.0.2');
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $node->accessibleNodes()->attach($node);
    $project = Project::withoutEvents(static fn () => Project::query()->forceCreate([
        'name' => 'Host deploy proof', 'slug' => 'host-deploy-proof', 'code' => 'HDP', 'type' => 'node-package',
        'repository_url' => $checkout['repository'], 'repository_identity' => 'github.com/octocat/hello-world',
        'source_access' => 'github_app', 'default_branch' => $checkout['branch'],
    ]));
    Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $checkout['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => $checkout['home'], 'root' => '.', 'status' => 'active',
        'branch' => $checkout['branch'], 'source_layout' => 'checkout', 'first_setup_pending' => false,
        'seed_commit' => $checkout['before'],
    ]));
    app(ProjectDevelopmentDeployStepStore::class)->create($project,
        new DevelopmentDeployStep('observe-head', 'git rev-parse --verify HEAD > .git/orbit-proof-head', 30), null, null);

    return;
}

if ($phase === 'check-fixture') {
    $instance = Instance::query()->findOrFail($checkout['id']);
    fact($instance->placedOnAppDev() && $instance->name === 'default' && ! $instance->runtime()->exists(), 'host_fixture');
    fact($instance->checkout_path === $checkout['home'] && $instance->seed_commit === $checkout['before'], 'checkout_fixture');

    return;
}

if ($phase === 'keys') {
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
if ($phase === 'capabilities') {
    fact(app(RustHostDeploy::class)->available(2), 'deploy_capabilities');

    return;
}
if ($phase === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);

    return;
}

if ($phase === 'cleanup') {
    $op = Operation::query()->first();
    if ($op !== null) {
        $vault = app(SwampScheduleWorkflows::class);
        $vault->deleteSecret('orbit-control-inputs', 'development-deploy-operation-'.$op->id.'-step-0');
        $vault->deleteSecret('orbit-control-inputs', 'development-deploy-operation-'.$op->id.'-credential');
    }
    fact(glob($base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs/*.enc') === [], 'private_vault_absent');

    return;
}

fact($phase === 'observe', 'phase');
$operation = Operation::query()->sole();
$data = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$run = $operation->state['swamp_run_id'] ?? '';
fact($owner === 'rust' ? RustReceiptPlan::owns($operation) && $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'worker_owner');
$result = $data['result'];
fact($data['kind'] === 'instance.deploy' && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['commit'] === $checkout['after'] && $result['failed_step'] === null, 'public_result');
fact($operation->lock_key === null, 'no_database_target_hold');
$history = InstanceDeployment::query()->whereKey($result['deployment_id'])->sole();
fact($history->instance_id === $checkout['id'] && $history->commit === $checkout['after'] && $history->status === 'succeeded', 'deployment_history');
$instance = Instance::query()->findOrFail($checkout['id']);
fact($instance->seed_path === $checkout['home'] && $instance->seed_repository === $checkout['home'] && $instance->seed_commit === $checkout['after'], 'seed_projection');
$evidence = [
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => ['commit' => $result['commit'], 'failed_step' => $result['failed_step']],
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => ['owner_verified' => true, 'terminal_projection' => true, 'deployment_history' => true, 'seed_projection' => true, 'no_database_target_hold' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->orderBy('id')->get()->keyBy('name');
    foreach (['account', 'fetch', 'worktree', 'ancestry', 'others-0', 'tree-0', 'checkout', 'project-script', 'worktree-final'] as $name) {
        fact($steps->get($name)?->status === 'done' && $steps->get($name)?->node_id === 2, 'expected_step');
    }
    $script = $operation->state['engine']['project_script'] ?? [];
    fact(($script['exit_code'] ?? null) === 0 && preg_match('/\A[a-f0-9-]{36}\z/', $script['run_id'] ?? '') === 1
        && ($script['step_id'] ?? null) === $steps->get('project-script')->id, 'script_run_bound');
    $evidence['project_script_run_id'] = $script['run_id'];
    $evidence['orders'] = $steps->whereNotNull('first_order_expires_ms')->count();
    $evidence['reads'] = $steps->whereNull('first_order_expires_ms')->where('name', '!=', 'project-script')->count();
}
echo json_encode($evidence, JSON_THROW_ON_ERROR), "\n";
