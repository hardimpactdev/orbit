<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\InstanceTransfer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $phase, $base, $fixture] = $argv;
umask(0077);

function check(bool $condition, string $step): void
{
    if (! $condition) {
        fwrite(STDERR, "transfer-fixture-check: $step\n");
        exit(1);
    }
}

check(preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) === 1 && $base === "/var/tmp/mig-transfer-$fixture", 'identity');
check(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'database');
require 'vendor/autoload.php';
(require 'bootstrap/app.php')->make(Kernel::class)->bootstrap();
$checkpoint = 'bootstrap';
set_exception_handler(static function (Throwable $failure) use (&$checkpoint): never {
    fprintf(STDERR, "Transfer fixture %s at line %d during %s\n", $failure::class, $failure->getLine(), $checkpoint);
    if ($failure instanceof ResourceOperationException && preg_match('/\A[a-z0-9_.]+\z/', $failure->errorCode) === 1) {
        fprintf(STDERR, "Transfer queue refusal %s at %s:%d\n", $failure->errorCode, basename($failure->getFile()), $failure->getLine());
    }
    if ($failure instanceof PDOException && isset($failure->errorInfo[2])
        && preg_match('/\A[A-Za-z0-9_ .,:-]{1,160}\z/', $failure->errorInfo[2]) === 1) {
        fwrite(STDERR, $failure->errorInfo[2]."\n");
    }
    exit(1);
});
check(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'isolated_database');
$config = json_decode(file_get_contents("$base/checkout.json"), true, flags: JSON_THROW_ON_ERROR);
$origin = "https://git.transfer.test/$fixture.git";
$domain = "transfer-$fixture.transfer.test";
$root = "/home/orbit/transfer-$fixture";
$source = "$root/source";
$destination = "$root/apps/transfer-proof/owner";

switch ($phase) {
    case 'seed':
        check(! Node::query()->exists() && ! Instance::query()->exists(), 'empty_fixture');
        $checkpoint = 'cluster';
        $cluster = Cluster::query()->create(['name' => 'transfer-proof', 'tld' => 'transfer.test', 'state' => 'active']);
        $checkpoint = 'nodes';
        $nodes = [];
        foreach ([1 => 'gateway', 2 => 'source', 3 => 'destination'] as $id => $role) {
            [$type, $key] = explode(' ', trim(file_get_contents("$base/keys/$role.pub")), 3);
            $address = $config['addresses'][$role];
            check(filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false, 'node_address');
            $nodes[$id] = Node::withoutEvents(fn (): Node => Node::query()->forceCreate([
                'id' => $id,
                'name' => "transfer-proof-$role",
                'status' => 'active',
                'platform' => 'linux',
                'architecture' => 'x86_64',
                'wireguard_ip' => $address,
                'public_ssh_host' => $address,
                'user' => 'orbit',
                'ssh_host_key_type' => $type,
                'ssh_host_key' => $key,
                'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '='),
                'cluster_id' => $id === 1 ? null : $cluster->id,
                'settings' => ['apps' => ['path' => "$root/apps"]],
            ]));
        }
        $checkpoint = 'roles';
        foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
            $nodes[1]->roles()->create(['role' => $role, 'status' => 'active']);
        }
        foreach ([2, 3] as $id) {
            $nodes[$id]->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        }
        $nodes[2]->roles()->create(['role' => RoleName::Router, 'status' => 'active', 'cluster_id' => $cluster->id]);
        $nodes[1]->accessibleNodes()->syncWithoutDetaching([2, 3]);

        $checkpoint = 'project';
        $project = Project::withoutEvents(fn (): Project => Project::query()->create([
            'name' => 'Transfer proof',
            'slug' => 'transfer-proof',
            'code' => 'TRF',
            'type' => 'symfony-app',
            'repository_url' => $origin,
            'repository_identity' => GitRepositoryIdentity::derive($origin),
            'default_branch' => 'main',
            'root' => 'public',
            'php_version' => '8.5',
            'source_facts_captured_at' => now(),
        ]));
        $checkpoint = 'instance';
        $instance = Instance::query()->create([
            'project_id' => $project->id,
            'node_id' => 2,
            'name' => 'owner',
            'checkout_path' => $source,
            'source_layout' => 'checkout',
            'root' => 'public',
            'branch' => 'main',
            'starting_commit' => $config['head'],
            'status' => 'reserved',
            'source_is_laravel' => false,
            'first_setup_pending' => false,
            'provisioning_step' => 'active',
        ]);
        $checkpoint = 'route';
        $route = Route::query()->create([
            'project_id' => $project->id,
            'cluster_id' => $cluster->id,
            'kind' => 'app',
            'provenance' => 'explicit',
            'publication' => 'private',
            'domain' => $domain,
            'status' => 'pending',
        ]);
        $checkpoint = 'route_targets';
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $checkpoint = 'route_activation';
        $route->update(['status' => 'active', 'sites_published' => true]);
        $checkpoint = 'instance_activation';
        $instance->update(['status' => 'active']);
        $checkpoint = 'environment';
        $instance->environmentValues()->create([
            'env_key' => 'PROOF_VALUE',
            'env_value' => trim(file_get_contents("$base/keys/env-value")),
        ]);
        $checkpoint = 'baseline';
        $sites = app(DevelopmentSiteRepository::class)->renderAll();
        foreach ([2 => 'source', 3 => 'destination'] as $id => $role) {
            $baseline = app(NativeRoutePublicationInput::class)->snapshot($nodes[$id]->refresh(), $sites, true);
            file_put_contents("$base/$role.Caddyfile", $baseline['caddy']['content']);
        }
        echo json_encode(['instance' => $instance->id, 'route' => $route->id, 'source' => $source, 'destination' => $destination, 'domain' => $domain], JSON_THROW_ON_ERROR), "\n";
        break;

    case 'settle':
        app()->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'queue':
        $kernel = app(Kernel::class);
        $events = app(\Illuminate\Contracts\Debug\ExceptionHandler::class);
        if ($events instanceof \Illuminate\Foundation\Exceptions\Handler) {
            $events->reportable(static function (ResourceOperationException $failure): void {
                if (preg_match('/\A[a-z0-9_.]+\z/', $failure->errorCode) === 1) {
                    fprintf(STDERR, "Transfer queue refusal %s at %s:%d\n", $failure->errorCode, basename($failure->getFile()), $failure->getLine());
                }
            });
        }
        exit($kernel->call('queue:work', ['connection' => 'gateway', '--queue' => 'operation-starts',
            '--stop-when-empty' => true, '--sleep' => 0, '--tries' => 1, '--timeout' => 150]));

    case 'observe':
        $owner = trim(file_get_contents("$base/owner"));
        $seed = json_decode(file_get_contents("$base/seed.json"), true, flags: JSON_THROW_ON_ERROR);
        $operation = Operation::query()->where('kind', 'instance.transfer')->sole();
        check((data_get($operation->state, 'engine.owner') === 'rust') === ($owner === 'rust'), 'requested_owner');
        check($operation->status->value === 'succeeded' && $operation->target_id === $seed['instance'] && $operation->lock_key === null, 'terminal');
        $transfer = InstanceTransfer::query()->where('instance_id', $operation->target_id)->sole();
        check($transfer->status->value === 'completed' && $transfer->cutover_at !== null && $transfer->completed_at !== null, 'transfer_completed');
        $instance = Instance::query()->findOrFail($operation->target_id);
        check($instance->status->value === 'active' && $instance->node_id === 3 && $instance->checkout_path === $destination, 'destination_placement');
        $route = Route::query()->findOrFail($seed['route']);
        check($route->domain === $domain && $route->status->value === 'active' && $route->sites_published
            && $route->targets()->sole()->instance_id === $instance->id, 'same_private_route');
        echo json_encode(['operation_id' => $operation->id, 'placement_transferred' => true, 'same_instance' => true,
            'same_private_route' => true, 'instance_lock_released' => true], JSON_THROW_ON_ERROR), "\n";
        break;

    default:
        exit(2);
}
