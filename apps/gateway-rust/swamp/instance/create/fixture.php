<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceMachineName;
use App\Domain\Nodes\RoleName;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

[$script, $phase, $base, $fixture] = $argv;
umask(0077);
$checkpoint = 'bootstrap';


function check(bool $value, string $label): void
{
    if (! $value) {
        fwrite(STDERR, "fixture-check: $label\n");
        throw new RuntimeException($label);
    }
}

check(preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) === 1 && $base === "/var/tmp/mig-create-$fixture", 'identity');
check(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'db_environment');
require 'vendor/autoload.php';
(require 'bootstrap/app.php')->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use (&$checkpoint): never {
    fprintf(STDERR, "Fixture %s at line %d during %s\n", $failure::class, $failure->getLine(), $checkpoint);
    exit(1);
});
check(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'isolated_database');
$seedId = 1000000000 + (int) hexdec(substr($fixture, 3, 7));

switch ($phase) {
    case 'seed':
        check(! Node::query()->exists() && ! Instance::query()->exists(), 'empty_fixture');
        $origin = "https://git.create.test/$fixture.git";
        $head = trim(file_get_contents("$base/head"));
        check(preg_match('/\A[a-f0-9]{40}\z/', $head) === 1, 'source_commit');
        [$hostType, $hostKey] = explode(' ', trim(file_get_contents("$base/keys/host.pub")), 3);
        $node = static fn (int $id, string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->forceCreate([
            'id' => $id,
            'name' => $name,
            'status' => 'active',
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'wireguard_ip' => $address,
            'public_ssh_host' => $address,
            'user' => 'orbit',
            'ssh_host_key_type' => $hostType,
            'ssh_host_key' => $hostKey,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($hostKey, true), true)), '='),
            'tld' => "node-$id.create.test",
            'settings' => ['apps' => ['path' => '/home/orbit/apps']],
        ]));
        $checkpoint = 'roles';
        $gateway = $node(1, 'create-proof-gateway', '127.0.0.1');
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        $development = $node(2, 'create-proof-development', '127.0.0.2');
        $development->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $development->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
        $development->forceFill(['instance_bridge' => '10.253.1.240/28', 't3_port_last' => 3985])->save();
        $gateway->accessibleNodes()->syncWithoutDetaching([$development->id]);
        $checkpoint = 'project';
        $project = Project::withoutEvents(static fn (): Project => Project::query()->forceCreate([
            'id' => $seedId,
            'name' => 'Create proof',
            'slug' => 'create-proof',
            'code' => 'CRP',
            'type' => 'node-package',
            'root' => '.',
            'repository_url' => $origin,
            'repository_identity' => GitRepositoryIdentity::derive($origin),
            'default_branch' => 'main',
            'container_server' => 'conn',
            'source_facts_captured_at' => now(),
        ]));
        $checkpoint = 'instance';
        $default = Instance::query()->forceCreate([
            'id' => $seedId,
            'project_id' => $project->id,
            'node_id' => $development->id,
            'name' => 'default',
            'checkout_path' => InstanceHostIntent::Workspace,
            'source_layout' => 'checkout',
            'branch' => 'main',
            'starting_commit' => $head,
            'status' => 'active',
            'source_is_laravel' => false,
            'first_setup_pending' => false,
            'provisioning_step' => 'active',
        ]);
        $checkpoint = 'runtime';
        $runtime = InstanceRuntime::query()->forceCreate([
            'instance_id' => $default->id, 'node_id' => $development->id,
            'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$default->id,
            'bridge_address' => '10.253.1.242', 'power_state' => 'running',
            'runtime_version' => 'fixture', 'agent_version' => 'fixture',
            'seed_commit' => $head, 'seed_composable' => true, 'seed_taken_at' => now(),
            'seed_agent_digest' => RefreshDefaultAgentInstructions::wanted($project),
        ]);
        echo json_encode(['project_id' => $project->id, 'seed_name' => $runtime->container_name, 'node_id' => $development->id], JSON_THROW_ON_ERROR), "\n";
        break;

    case 'seed-files':
        $default = Instance::query()->findOrFail($seedId);
        $runtime = InstanceRuntime::query()->where('instance_id', $default->id)->sole();
        $containers = app(InstanceContainer::class);
        echo json_encode([
            'items' => $containers->seedFiles($default, $runtime),
            'ca' => file_get_contents("$base/home/ca/root.pem"),
            'services_digest' => InstanceContainer::servicesDigest([]),
            'workspace' => InstanceHostIntent::Workspace,
        ], JSON_THROW_ON_ERROR);
        break;

    case 'keys':
        $signing = sodium_crypto_sign_keypair();
        file_put_contents("$base/keys/executor-key", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/executor-public", base64_encode(sodium_crypto_sign_publickey($signing))."\n");
        file_put_contents("$base/keys/nats-account", NatsCredentials::newSeed());
        break;

    case 'nats':
        $config = GatewayBus::config();
        check(is_string($config), 'nats_configuration');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/keys/nats-worker", GatewayBus::gatewaySeed());
        break;

    case 'report':
        exit(app(EngineBus::class)->supportsNodePlan(2, ['incus.instance.ensure', 'file.ensure', 'git.fetch'], []) ? 0 : 1);

    case 'settle':
        app()->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'observe':
        $owner = trim(file_get_contents("$base/owner"));
        $operation = Operation::query()->where('kind', 'instance.create')->sole();
        $instance = Instance::query()->findOrFail($operation->target_id);
        check($operation->status->value === 'succeeded' && $operation->lock_key === null && $instance->id === $seedId + 1, 'create_succeeded');
        check((data_get($operation->state, 'engine.owner') === 'rust') === ($owner === 'rust'), 'requested_owner');
        check($instance->starting_commit === trim(file_get_contents("$base/head")), 'projected_commit');
        $runtime = $instance->runtime()->sole();
        check($runtime->workspace_baseline !== null && $runtime->power_state->value === 'running', 'workspace_baseline');
        $completion = Operation::query()->findOrFail($operation->result['completion_operation_id']);
        check($completion->kind === 'instance.complete' && $completion->target_id === $instance->id
            && $completion->status->value === 'succeeded' && $instance->status->value === 'active', 'completion_active');
        $conn = ConnEnvironment::query()->where('instance_id', $instance->id)->sole();
        check($conn->node_id === $instance->node_id && $conn->admin_session_expires_at->isFuture(), 'projected_conn');
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->where('status', 'done')
            ->where('node_id', '>', 0)->orderBy('id')->get(['id', 'name', 'action', 'sends', 'done_ms']);
        check($steps->isNotEmpty(), 'signed_receipts');
        echo json_encode(['operation_id' => $operation->id, 'succeeded' => true, 'completion_active' => true,
            'conn_environment_id' => $conn->environment_id, 'receipt_steps' => $steps->all(),
            'hostname' => InstanceMachineName::intent($instance)['hostname'],
            'instance_id' => $instance->id, 'guest_name' => $runtime->container_name,
            'checkout_matches_seed' => true], JSON_THROW_ON_ERROR), "\n";
        break;
    default:
        exit(2);
}
