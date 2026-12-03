<?php

declare(strict_types=1);

use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $phase, $base, $fixture] = $argv;
umask(0077);
function requireFixture(bool $condition, string $step): void
{
    if (! $condition) {
        fwrite(STDERR, "migrate-fixture-check: {$step}\n");
        exit(1);
    }
}

set_exception_handler(static function (Throwable $failure): never {
    fprintf(STDERR, "Migrate fixture %s at %s:%d\n", $failure::class, basename($failure->getFile()), $failure->getLine());
    if ($failure instanceof ResourceOperationException && preg_match('/\A[a-z0-9_.]+\z/', $failure->errorCode) === 1) {
        fprintf(STDERR, "Migrate fixture refusal %s\n", $failure->errorCode);
    }
    exit(1);
});
requireFixture(preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) === 1 && $base === "/var/tmp/mig-migrate-$fixture", 'identity');
requireFixture(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'database');
require 'vendor/autoload.php';
(require 'bootstrap/app.php')->make(Kernel::class)->bootstrap();
requireFixture(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'isolated_database');

$config = json_decode(file_get_contents("$base/checkout.json"), true, flags: JSON_THROW_ON_ERROR);
$origin = "https://git.migrate.test/$fixture.git";
$domain = "migrate-$fixture.migrate.test";
$root = "/home/orbit/migrate-$fixture";
$checkout = "$root/checkout";

switch ($phase) {
    case 'seed':
        requireFixture(! Node::query()->exists() && ! Instance::query()->exists(), 'empty_fixture');
        $cluster = Cluster::query()->create(['name' => 'migrate-proof', 'tld' => 'migrate.test', 'state' => 'active']);
        $nodes = [];
        foreach ([1 => 'gateway', 2 => 'source'] as $id => $role) {
            [$type, $key] = explode(' ', trim(file_get_contents("$base/keys/$role.pub")), 3);
            $address = $config['addresses'][$role];
            requireFixture(filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false, 'node_address');
            $nodes[$id] = Node::withoutEvents(fn (): Node => Node::query()->forceCreate([
                'id' => $id, 'name' => "migrate-proof-$role", 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
                'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
                'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
                'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '='),
                'cluster_id' => $id === 1 ? null : $cluster->id, 'settings' => ['apps' => ['path' => "$root/apps"]],
            ]));
        }
        foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
            $nodes[1]->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $nodes[2]->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $nodes[2]->roles()->create(['role' => RoleName::Router, 'status' => 'active', 'cluster_id' => $cluster->id]);
        $nodes[2]->forceFill(['instance_bridge' => $config['bridge_cidr'], 't3_port_last' => 3985])->save();
        $nodes[1]->accessibleNodes()->syncWithoutDetaching([2]);

        $project = Project::withoutEvents(fn (): Project => Project::query()->create([
            'name' => 'Migrate proof', 'slug' => 'migrate-proof', 'code' => 'MIG', 'type' => 'symfony-app',
            'repository_url' => $origin, 'repository_identity' => GitRepositoryIdentity::derive($origin),
            'default_branch' => 'main', 'php_version' => '8.5', 'root' => 'public',
        ]));
        $instance = Instance::query()->create([
            'project_id' => $project->id, 'node_id' => 2, 'name' => 'default',
            'checkout_path' => $checkout, 'source_layout' => 'checkout', 'root' => 'public',
            'branch' => 'main', 'starting_commit' => $config['head'], 'status' => 'active',
            'source_is_laravel' => false, 'first_setup_pending' => false, 'provisioning_step' => 'active',
        ]);
        $route = Route::query()->create([
            'project_id' => $project->id, 'cluster_id' => $cluster->id, 'kind' => 'app',
            'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending',
        ]);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);
        $process = Process::query()->create([
            'owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => "proof-$fixture",
            'runtime' => 'systemd', 'runtime_config' => ['command' => ['/usr/bin/sleep', 'infinity']],
            'working_directory' => $checkout, 'restart_policy' => 'on-failure', 'keep_alive' => true,
            'desired_state' => 'running', 'status' => 'active',
        ]);
        $renderer = app(SystemdProcessRenderer::class);
        $target = app(ProcessTargetResolver::class)->forPreparation($instance);
        file_put_contents("$base/source.service", $renderer->render($process, $target, new ManagedUserAccount('orbit', 'orbit', '/home/orbit')));
        $sites = app(DevelopmentSiteRepository::class)->renderAll();
        $baseline = app(NativeRoutePublicationInput::class)->snapshot($nodes[2]->refresh(), $sites, true);
        file_put_contents("$base/source.Caddyfile", $baseline['caddy']['content']);
        echo json_encode(['instance' => $instance->id, 'route' => $route->id, 'process' => $process->id,
            'unit' => $renderer->unitName($process), 'checkout' => $checkout, 'domain' => $domain], JSON_THROW_ON_ERROR), "\n";
        break;

    case 'settle':
        app()->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'queue':
        $handler = app(\Illuminate\Contracts\Debug\ExceptionHandler::class);
        if ($handler instanceof \Illuminate\Foundation\Exceptions\Handler) {
            $handler->reportable(static function (ResourceOperationException $failure): void {
                if (preg_match('/\A[a-z0-9_.]+\z/', $failure->errorCode) === 1) {
                    fprintf(STDERR, "Migrate queue refusal %s at %s:%d\n", $failure->errorCode, basename($failure->getFile()), $failure->getLine());
                }
            });
        }
        exit(app(Kernel::class)->call('queue:work', ['connection' => 'gateway', '--queue' => 'operation-starts',
            '--stop-when-empty' => true, '--sleep' => 0, '--tries' => 1, '--timeout' => 150]));

    case 'observe':
        $operation = Operation::query()->where('kind', 'instance.migrate')->sole();
        $owner = trim(file_get_contents("$base/owner"));
        $engine = \App\Infrastructure\Engine\RustReceiptPlan::owns($operation);
        requireFixture($engine === ($owner === 'rust'), 'engine_owner');
        if ($engine) {
            $receipts = \App\Models\OperationEngineStep::query()->where('operation_id', $operation->id)->where('status', 'done')->pluck('name')->all();
            requireFixture(array_diff(['read-first-seed', 'write-first-seed-manifest', 'verify-migrated-guest-process',
                'probe-migrated-route', 'retire-host-checkout'], $receipts) === [], 'engine_receipts');
        }
        $seed = json_decode(file_get_contents("$base/seed.json"), true, flags: JSON_THROW_ON_ERROR);
        $instance = Instance::query()->findOrFail($seed['instance']);
        $runtime = $instance->runtime()->sole();
        requireFixture($operation->status->value === 'succeeded' && $operation->target_id === $instance->id && $operation->lock_key === null, 'terminal');
        requireFixture($runtime->operation_id === $operation->id && $runtime->power_state->value === 'running'
            && $runtime->seed_commit === $config['head'], 'runtime_seed');
        requireFixture(is_string($instance->retained_git_path) && $instance->retained_git_at !== null, 'retention');
        requireFixture(Route::query()->findOrFail($seed['route'])->targets()->sole()->instance_id === $instance->id, 'same_private_route');
        echo json_encode(['operation_id' => $operation->id, 'engine_owner_checked' => true, 'same_instance' => true, 'seed_commit_matches' => true,
            'route_retained' => true, 'retained_path' => $instance->retained_git_path,
            'project' => $runtime->incus_project, 'guest' => $runtime->container_name,
            'workspace' => $operation->input['container']['workspace']], JSON_THROW_ON_ERROR), "\n";
        break;

    default:
        exit(2);
}
