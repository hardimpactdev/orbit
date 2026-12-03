<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceEnvironmentValue;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $phase, $base, $fixture] = $argv;
umask(0077);

function requireFixture(bool $condition, string $check): void
{
    if (! $condition) {
        fwrite(STDERR, "fixture-check: $check\n");
        throw new RuntimeException($check);
    }
}

requireFixture(preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) === 1 && $base === "/var/tmp/mig-clone-$fixture", 'fixture_identity');
requireFixture(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'fixture_database');
require 'vendor/autoload.php';
(require 'bootstrap/app.php')->make(Kernel::class)->bootstrap();
$checkpoint = 'bootstrap';
set_exception_handler(static function (Throwable $failure) use (&$checkpoint): never {
    fprintf(STDERR, "Fixture %s at line %d during %s\n", $failure::class, $failure->getLine(), $checkpoint);
    if ($failure instanceof PDOException && isset($failure->errorInfo[2])
        && preg_match('/\A[A-Za-z0-9_ .,:-]{1,160}\z/', $failure->errorInfo[2]) === 1
        && preg_match('/\A(?:An? [A-Z][a-z]+ (?:requires|must)|CHECK constraint failed: [a-z_]+\z|NOT NULL constraint failed: [a-z_.]+\z|UNIQUE constraint failed: [a-z_., ]+\z|FOREIGN KEY constraint failed\z)/', $failure->errorInfo[2]) === 1) {
        fwrite(STDERR, $failure->errorInfo[2]."\n");
    }
    exit(1);
});
requireFixture(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'isolated_database');

$checkout = "/home/orbit/apps/clone-$fixture";
$scenario = trim(file_get_contents("$base/scenario"));
$private = $scenario === 'private';
$origin = $private ? "https://github.com/orbit-proof/$fixture.git" : "https://git.clone.test/$fixture.git";
$domain = "preview-$fixture.clone.test";
$source = json_decode(file_get_contents("$base/checkout.json"), true, flags: JSON_THROW_ON_ERROR);
requireFixture($source['path'] === $checkout && $source['origin'] === $origin
    && preg_match('/\A[a-f0-9]{40}\z/', $source['head']) === 1, 'candidate_identity');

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
            'tld' => $id === 3 ? 'clone.test' : "node-$id.clone.test",
            'settings' => ['apps' => ['path' => '/home/orbit/apps']],
        ]));
        $checkpoint = 'roles';
        $gateway = $node(1, 'clone-proof-gateway', '127.0.0.1');
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        $gateway->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
        $development = $node(2, 'clone-proof-development', '127.0.0.2');
        $development->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $production = $node(3, 'clone-proof-production', '127.0.0.4');
        $production->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
        $gateway->accessibleNodes()->syncWithoutDetaching([$development->id, $production->id]);

        // This ID gives the private fixture an account name distinct from managed production accounts.
        $projectId = 1000000000 + (int) hexdec(substr($fixture, 3, 7));
        if ($private) {
            $checkpoint = 'github_app';
            app(GitHubAppStore::class)->put(new GitHubAppCredentials(
                7, 'clone-proof', 'Clone proof', 'orbit-proof', 'organization',
                'https://github.com/apps/clone-proof', file_get_contents("$base/keys/github-app.pem"),
            ));
        }
        $checkpoint = 'project';
        $project = Project::withoutEvents(static fn (): Project => Project::query()->forceCreate([
            'id' => $projectId,
            'name' => 'Clone proof',
            'slug' => 'clone-proof',
            'code' => 'CLN',
            'type' => 'symfony-app',
            'repository_url' => $origin,
            'repository_identity' => GitRepositoryIdentity::derive($origin),
            'default_branch' => 'main',
            'root' => 'public',
            'php_version' => '8.5',
            'source_facts_captured_at' => now(),
        ]));
        $checkpoint = 'candidate';
        $candidate = Instance::query()->create([
            'project_id' => $project->id,
            'node_id' => $development->id,
            'name' => 'default',
            'checkout_path' => $checkout,
            'source_layout' => 'checkout',
            'root' => 'public',
            'branch' => 'main',
            'starting_commit' => $source['head'],
            'status' => 'reserved',
            'source_is_laravel' => false,
            'first_setup_pending' => false,
            'provisioning_step' => 'active',
        ]);
        $checkpoint = 'route';
        $route = Route::query()->create([
            'project_id' => $project->id,
            'node_id' => $development->id,
            'kind' => 'app',
            'provenance' => 'explicit',
            'publication' => 'private',
            'domain' => "candidate-$fixture.clone.test",
            'status' => 'pending',
        ]);
        $checkpoint = 'target';
        $route->targets()->create(['instance_id' => $candidate->id, 'position' => 0]);
        $checkpoint = 'route_activation';
        $route->update(['status' => 'active', 'sites_published' => true]);
        $checkpoint = 'candidate_activation';
        $candidate->update(['status' => 'active']);
        $checkpoint = 'environment';
        InstanceEnvironmentValue::query()->create([
            'instance_id' => $candidate->id, 'env_key' => 'PROOF_VALUE',
            'env_value' => trim(file_get_contents("$base/keys/env-value")),
        ]);
        echo json_encode(['candidate_id' => $candidate->id, 'production_node' => $production->id, 'project_id' => $project->id], JSON_THROW_ON_ERROR), "\n";
        break;

    case 'keys':
        $signing = sodium_crypto_sign_keypair();
        file_put_contents("$base/keys/executor-key", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/executor-public", base64_encode(sodium_crypto_sign_publickey($signing))."\n");
        file_put_contents("$base/keys/nats-account", NatsCredentials::newSeed());
        break;

    case 'nats':
        $config = GatewayBus::config();
        requireFixture(is_string($config), 'nats_configuration');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/keys/nats-worker", GatewayBus::gatewaySeed());
        break;

    case 'report':
        exit(app(EngineBus::class)->supportsNodePlan(2, ['git.worktree.read'], [])
            && app(EngineBus::class)->supportsNodePlan(3, ['git.fetch', 'config.apply'], ['config.caddy_staged_publication']) ? 0 : 1);

    case 'settle':
        app()->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'observe':
        $owner = trim(file_get_contents("$base/owner"));
        $operation = Operation::query()->where('kind', 'instance.clone')->sole();
        $result = json_decode(file_get_contents("$base/terminal.json"), true, flags: JSON_THROW_ON_ERROR)['data'];
        $target = Instance::query()->findOrFail($operation->target_id);
        $candidate = Instance::query()->findOrFail($target->clone_candidate_id);
        $route = $target->routes()->sole();
        if ($scenario === 'submodules') {
            requireFixture($operation->status->value === 'failed' && $operation->lock_key === null
                && $result['id'] === $operation->id, 'clone_refused');
            requireFixture((data_get($operation->state, 'engine.owner') === 'rust') === ($owner === 'rust'), 'requested_owner');
            requireFixture($candidate->status->value === 'active' && $candidate->starting_commit === $source['head']
                && ! $route->sites_published && $target->clone_completed_at === null, 'clone_refusal_state');
            echo json_encode(['operation_id' => $operation->id, 'recursive_submodules_refused' => true,
                'instance_lock_released' => true, 'preview_unpublished' => true], JSON_THROW_ON_ERROR), "\n";
            break;
        }
        requireFixture($operation->status->value === 'succeeded' && $operation->lock_key === null && $result['id'] === $operation->id, 'clone_terminal');
        requireFixture((data_get($operation->state, 'engine.owner') === 'rust') === ($owner === 'rust'), 'requested_owner');
        requireFixture($candidate->status->value === 'active' && $candidate->starting_commit === $source['head']
            && $candidate->checkout_path === $checkout && $target->status->value === 'active' && $target->node_id === 3
            && $target->checkout_path === $target->production_home.'/releases/initial'
            && $target->starting_commit === $source['head'] && $target->clone_completed_at !== null, 'clone_state');
        requireFixture($route->status->value === 'active' && $route->sites_published && $route->domain === $domain
            && $route->targets()->sole()->instance_id === $target->id, 'preview_state');
        requireFixture(InstanceEnvironmentValue::query()->where('instance_id', $target->id)->where('env_key', 'PROOF_VALUE')->sole()->env_value
            === trim(file_get_contents("$base/keys/env-value")), 'environment_projection');
        echo json_encode([
            'operation_id' => $operation->id, 'candidate_active' => true, 'clone_active' => true,
            'preview_active' => true, 'environment_copied' => true, 'instance_lock_released' => true,
        ], JSON_THROW_ON_ERROR), "\n";
        break;

    default:
        exit(2);
}
