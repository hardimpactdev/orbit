<?php

declare(strict_types=1);

use App\Domain\AgentView\AgentStateView;
use App\Domain\Instances\InstanceRemovalStep;
use App\Domain\Nodes\RoleName;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\Node;
use App\Models\NodeFact;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

[$script, $phase, $base, $fixture] = $argv;
umask(0077);

function requireFixture(bool $condition, string $check): void
{
    if (! $condition) {
        throw new RuntimeException("fixture-check: {$check}");
    }
}

function fixtureFailure(Throwable $failure): never
{
    $message = $failure->getMessage();
    $allowed = '/\Afixture-check: [a-z_]+\z|(?:Invalid [A-Za-z ]+ contract|FOREIGN KEY constraint failed|(?:UNIQUE|CHECK) constraint failed: [a-z_.]+)/';
    fprintf(STDERR, "%s at line %d\n",
        preg_match($allowed, $message, $check) === 1 ? $check[0] : $failure::class,
        $failure->getLine());
    exit(1);
}

set_exception_handler(fixtureFailure(...));

requireFixture(preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) === 1, 'fixture_identity');
requireFixture($base === "/var/tmp/mig-restore-{$fixture}" && realpath($base) === $base, 'fixture_base');
requireFixture(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'fixture_database');

require 'vendor/autoload.php';
try {
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
} catch (Throwable $failure) {
    fixtureFailure($failure);
}
set_exception_handler(fixtureFailure(...));
requireFixture(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'isolated_database');

$domain = "restore-{$fixture}.test";
$checkout = "/home/orbit/apps/restore-{$fixture}";
$origin = "https://example.invalid/restore-{$fixture}.git";

switch ($phase) {
    case 'seed':
        requireFixture(! Node::query()->exists() && ! Instance::query()->exists(), 'empty_fixture');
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
            'tld' => $id === 2 ? 'test' : null,
            'settings' => ['apps' => ['path' => '/home/orbit/apps']],
        ]));
        $gateway = $node(1, 'restore-proof-gateway', '127.0.0.1');
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        $gateway->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
        $serving = $node(2, 'restore-proof-app-dev', '127.0.0.2');
        $serving->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $gateway->accessibleNodes()->syncWithoutDetaching([$serving->id]);

        $observed = json_decode(file_get_contents("$base/checkout.json"), true, flags: JSON_THROW_ON_ERROR);
        requireFixture($observed['path'] === $checkout && $observed['origin'] === $origin
            && preg_match('/\A[a-f0-9]{40}\z/', $observed['head']) === 1, 'live_checkout_identity');
        $project = Project::withoutEvents(static fn (): Project => Project::query()->forceCreate([
            'name' => 'Restore proof',
            'slug' => 'restore-proof',
            'code' => 'RST',
            'type' => 'node-package',
            'repository_url' => $origin,
            'repository_identity' => GitRepositoryIdentity::derive($origin),
            'default_branch' => 'main',
            'root' => 'public',
        ]));
        $instance = Instance::query()->create([
            'project_id' => $project->id,
            'node_id' => $serving->id,
            'name' => 'proof',
            'checkout_path' => $checkout,
            'source_layout' => 'checkout',
            'root' => 'public',
            'branch' => 'main',
            'starting_commit' => $observed['head'],
            'status' => 'active',
        ]);
        $route = Route::query()->create([
            'project_id' => $project->id,
            'node_id' => $serving->id,
            'kind' => 'app',
            'provenance' => 'explicit',
            'publication' => 'private',
            'domain' => $domain,
            'status' => 'pending',
        ]);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);

        $process = Process::query()->create([
            'owner_type' => Node::class,
            'owner_id' => $serving->id,
            'name' => "restore-{$fixture}",
            'runtime' => 'docker',
            'runtime_config' => ['image' => 'localhost/restore-proof:18.6-bookworm', 'command' => ['postgres']],
            'restart_policy' => 'unless-stopped',
            'keep_alive' => true,
            'desired_state' => 'running',
            'status' => 'active',
        ]);
        $server = DatabaseServer::query()->create([
            'slug' => "restore-{$fixture}",
            'process_id' => $process->id,
            'node_id' => $serving->id,
            'driver' => 'pgsql',
            'tag' => '18.6',
            'port' => 5432,
            'root_password' => trim(file_get_contents("$base/keys/database-password")),
            'status' => 'active',
        ]);
        $connection = DatabaseConnection::query()->create([
            'slug' => "restore-{$fixture}",
            'driver' => 'pgsql',
            'node_id' => $serving->id,
            'database_server_id' => $server->id,
            'owner_instance_id' => $instance->id,
            'host' => $serving->wireguard_ip,
            'port' => 5432,
            'database' => 'restore_fixture_live',
            'username' => 'restore_fixture_app',
            'password' => trim(file_get_contents("$base/keys/connection-password")),
        ]);
        $container = app(DockerProcessRenderer::class)->containerName($process);

        $removal = InstanceRemoval::query()->create([
            'id' => (string) Str::uuid(),
            'requested_instance_id' => $instance->id,
            'requested_name' => $instance->name,
            'kind' => 'destroy',
            'force' => true,
            'inventory_digest' => hash('sha256', json_encode($observed, JSON_THROW_ON_ERROR)),
            'total' => 1,
            'status' => 'removing',
            'current_step' => InstanceRemovalStep::SourcePreparation,
            'native_intent' => [
                'direct_destroy' => [
                    'runtime' => ['processes' => [], 'schedules' => []],
                    'teardown' => [],
                    'database' => [
                        'connection_ids' => [$connection->id],
                        'sqlite' => [],
                        'servers' => [[
                            'server_id' => $server->id,
                            'node_id' => $serving->id,
                            'intent' => ['driver' => 'pgsql', 'container' => $container, 'databases' => ['restore_fixture_live']],
                        ]],
                    ],
                ],
            ],
        ]);
        $removal->members()->create([
            'position' => 0,
            'instance_id' => $instance->id,
            'project_id' => $project->id,
            'node_id' => $serving->id,
            'route_id' => $route->id,
            'route_ids' => [$route->id],
            'name' => $instance->name,
            'environment' => 'development',
            'source_layout' => $instance->source_layout,
            'repository_identity' => $project->repository_identity,
            'checkout_path' => $instance->checkout_path,
            'root' => $instance->root,
            'branch' => $instance->branch,
            'starting_commit' => $instance->starting_commit,
            'source_commit' => $observed['head'],
            'common_repository_path' => "$checkout/.git",
            'source_identity' => $observed['identity'] ?? hash('sha256', $checkout),
            'origin' => $origin,
            'linked_worktree_paths' => [],
            'source_digest' => hash('sha256', json_encode($observed, JSON_THROW_ON_ERROR)),
        ]);
        $instance->update(['status' => 'removing']);
        $route->update(['status' => 'retiring', 'sites_published' => false]);
        $removal->update([
            'status' => 'failed', 'current_step' => InstanceRemovalStep::RuntimeCleanup,
            'failed_step' => InstanceRemovalStep::RuntimeCleanup, 'error_code' => 'instance.removal_incomplete',
            'route_withdrawn_at' => now(),
        ]);
        Operation::query()->create([
            'kind' => 'instance.destroy', 'node_id' => $serving->id, 'target_type' => 'instance', 'target_id' => $instance->id,
            'status' => 'failed', 'sequence' => 1, 'attempts' => 1, 'finished_at' => now(), 'error_code' => 'instance.removal_incomplete',
            'input' => ['removal_id' => $removal->id], 'state' => [
                'swamp_run_id' => (string) Str::uuid(),
                'native_progress' => ['steps' => [
                    'withdraw' => ['name' => 'Withdraw the Route', 'status' => 'succeeded'],
                    'source' => ['name' => 'Remove the source', 'status' => 'skipped'],
                ]],
            ],
        ]);
        echo json_encode(['instance' => $instance->id, 'route' => $route->id, 'container' => $container, 'process' => $process->id, 'domain' => $domain], JSON_THROW_ON_ERROR);
        break;

    case 'checkout':
        $observed = json_decode(file_get_contents("$base/checkout.json"), true, flags: JSON_THROW_ON_ERROR);
        requireFixture($observed['path'] === $checkout && $observed['origin'] === $origin, 'checkout_observation');
        $view = app(AgentStateView::class);
        requireFixture($view instanceof CacheAgentStateView, 'real_agent_view_store');
        $view->putSubscriber(true, true, 1);
        $view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);
        NodeFact::query()->updateOrCreate(['node_id' => 2, 'kind' => 'checkout', 'subject' => $checkout], [
            'digest' => hash('sha256', json_encode($observed, JSON_THROW_ON_ERROR)), 'observed_at' => now(), 'received_at' => now(),
            'data' => ['application' => $checkout, 'top_level' => $checkout, 'origin' => $origin, 'head' => $observed['head']],
        ]);
        break;

    case 'keys':
        $signing = sodium_crypto_sign_keypair();
        $recipient = sodium_crypto_box_keypair();
        file_put_contents("$base/keys/executor-key", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/executor-public", base64_encode(sodium_crypto_sign_publickey($signing))."\n");
        file_put_contents("$base/keys/nats-account", NatsCredentials::newSeed());
        file_put_contents("$base/keys/database.key", base64_encode(sodium_crypto_box_secretkey($recipient))."\n");
        // The stand-in executor's key: a converge records its public half on the Node (docs/reference/executor.md#the-database-recipient-key).
        DB::table('nodes')->where('id', 2)->update(['executor_database_recipient' => base64_encode(sodium_crypto_box_publickey($recipient))]);
        break;

    case 'nats':
        $config = GatewayBus::config();
        requireFixture(is_string($config), 'nats_configuration');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/keys/nats-worker", GatewayBus::gatewaySeed());
        break;

    case 'report':
        $actions = ['account.read', 'file.read', 'file.ensure', 'tls.ensure_csr', 'ca.trust.ensure', 'config.apply',
            'docker.container.read', 'postgres.database.availability.read', 'postgres.database.journal.clear'];
        $features = ['tls.csr_input', 'config.caddy_staged_publication', 'docker.container.read_membership', 'docker.container.read_replay'];
        exit(app(EngineBus::class)->supportsNodePlan(2, $actions, $features) ? 0 : 1);

    case 'settle':
        $app->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'observe':
        $operation = Operation::query()->where('kind', 'instance.restore')->sole();
        $owner = trim(file_get_contents("$base/owner"));
        requireFixture($operation->status->value === 'succeeded' && $operation->lock_key === null, 'restore_terminal');
        requireFixture((data_get($operation->state, 'engine.owner') === 'rust') === ($owner === 'rust'), 'requested_owner');
        $result = $operation->result;
        $public = json_decode(file_get_contents("$base/terminal.json"), true, flags: JSON_THROW_ON_ERROR)['data'];
        $run = $operation->state['swamp_run_id'] ?? '';
        requireFixture($public['id'] === $operation->id && $public['kind'] === 'instance.restore'
            && $public['target_id'] === $operation->target_id && $public['result'] === $result
            && $public['status'] === 'succeeded', 'public_projection');
        requireFixture($owner === 'rust' ? $run === 'engine-'.$operation->id
            : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'operation_worker');
        $seed = json_decode(file_get_contents("$base/seed.json"), true, flags: JSON_THROW_ON_ERROR);
        requireFixture(($result['restored'] ?? false) === true && $result['instance_id'] === $operation->target_id
            && $result['instance_id'] === $seed['instance'] && $result['route_id'] === $seed['route'], 'restore_result');
        $instance = Instance::query()->findOrFail($result['instance_id']);
        $route = Route::query()->findOrFail($result['route_id']);
        $removal = InstanceRemoval::query()->findOrFail($result['removal_id']);
        requireFixture($instance->status->value === 'active' && $route->status->value === 'active'
            && $route->domain === $domain && $route->sites_published && $route->targets()->sole()->instance_id === $instance->id
            && $removal->status->value === 'abandoned' && $removal->members()->sole()->abandoned_at !== null,
            'restore_state_parity');
        echo json_encode(['operation_id' => $operation->id, 'ready' => true, 'restored' => true, 'same_route' => true,
            'abandoned_removal' => true, 'instance_lock_released' => true], JSON_THROW_ON_ERROR);
        break;

    default:
        exit(2);
}
