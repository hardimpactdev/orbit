<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceRemovalStatus;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\RustInstanceDestroy;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $action, $base, $fixture] = $argv;

function requireFact(bool $condition, string $failure): void
{
    if (! $condition) {
        throw new RuntimeException($failure);
    }
}

requireFact(preg_match('/\Amig-[a-f0-9]{24}\z/', $fixture) === 1 && $base === "/var/lib/{$fixture}", 'Fixture path mismatch');
requireFact(getenv('DB_DATABASE') === "$base/gateway.sqlite" && realpath("$base/gateway.sqlite") === "$base/gateway.sqlite", 'Fixture database mismatch');

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($action): never {
    fprintf(STDERR, "Fixture %s failed: %s at line %d\n", $action, $failure::class, $failure->getLine());
    exit(1);
});
requireFact(DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'Active database mismatch');

$guests = json_decode(file_get_contents("$base/guests.json"), true, flags: JSON_THROW_ON_ERROR);
$sourceId = 1000000000 + (int) hexdec(substr($fixture, 4, 7)) * 3;
$cloneId = $sourceId + 1;
$siblingId = $sourceId + 2;
requireFact([$guests['source'], $guests['clone'], $guests['sibling']] === [$sourceId, $cloneId, $siblingId], 'Incus identities mismatch');
$domains = ['clone' => "$fixture-copy.test", 'sibling' => "$fixture-sibling.test"];

switch ($action) {
    case 'seed':
        requireFact(! Node::query()->exists() && ! Instance::query()->exists() && ! Operation::query()->exists(), 'Database is not empty');
        $hostKey = explode(' ', trim(file_get_contents("$base/host.pub")), 3)[1];
        $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($hostKey, true), true)), '=');
        $node = static fn (int $id, string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->forceCreate([
            'id' => $id,
            'name' => $name,
            'status' => 'active',
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'wireguard_ip' => $address,
            'public_ssh_host' => $address,
            'user' => 'orbit',
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => $hostKey,
            'ssh_host_fingerprint' => $fingerprint,
            'settings' => ['apps' => ['path' => '/home/orbit/apps']],
            'instance_bridge' => $id === 2 ? '10.253.99.0/24' : null,
        ]));
        $gateway = $node(1, 'destroy-proof-gateway', '127.0.0.1');
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        $serving = $node(2, 'destroy-proof-app-dev', '127.0.0.2');
        $serving->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $serving->accessibleNodes()->syncWithoutDetaching([$serving->id]);
        $node(3, 'destroy-proof-swamp', '127.0.0.3')->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);

        $project = static fn (string $slug, string $code): Project => Project::withoutEvents(static fn (): Project => Project::query()->forceCreate([
            'name' => $slug,
            'slug' => $slug,
            'code' => $code,
            'type' => 'laravel-app',
            'php_version' => '8.5',
            'repository_url' => "https://github.com/orbit-fixture/{$slug}.git",
            'repository_identity' => GitRepositoryIdentity::derive("https://github.com/orbit-fixture/{$slug}.git"),
            'default_branch' => 'main',
            'root' => '.',
            'source_facts_captured_at' => now(),
        ]));
        $main = $project("$fixture-primary", 'DCP');
        $other = $project("$fixture-sibling", 'DCS');
        $create = static function (Project $project, int $id, string $name, string $address, ?int $source = null) use ($serving): Instance {
            $instance = Instance::query()->forceCreate([
                'id' => $id,
                'node_id' => $serving->id,
                'project_id' => $project->id,
                'name' => $name,
                'checkout_path' => "/home/orbit/destroy-proof-{$id}",
                'root' => '.',
                'status' => 'active',
                'branch' => $name === 'default' ? 'main' : $name,
                'starting_commit' => str_repeat('c', 40),
                'first_setup_pending' => false,
                'source_layout' => 'checkout',
            ]);
            InstanceRuntime::query()->create([
                'instance_id' => $id,
                'node_id' => $serving->id,
                'incus_project' => 'orbit-instances',
                'container_name' => "instance-{$id}",
                'bridge_address' => $address,
                'runtime_version' => 'destroy-proof',
                'agent_version' => 'destroy-proof',
                'power_state' => InstanceRuntimePowerState::Running,
                'clone_source_instance_id' => $source,
                'seed_commit' => str_repeat('c', 40),
            ]);
            $instance->update(['checkout_path' => InstanceContainer::workspaceOnNode($instance)]);

            return $instance;
        };
        $create($main, $sourceId, 'default', '10.253.99.2');
        $clone = $create($main, $cloneId, 'destroy-proof-copy', '10.253.99.3', $sourceId);
        $sibling = $create($other, $siblingId, 'default', '10.253.99.4');

        $routeIds = [];
        foreach (['clone' => $clone, 'sibling' => $sibling] as $role => $instance) {
            $route = Route::query()->create([
                'kind' => 'app',
                'project_id' => $instance->project_id,
                'node_id' => $serving->id,
                'provenance' => 'explicit',
                'publication' => 'private',
                'domain' => $domains[$role],
                'status' => 'pending',
            ]);
            $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
            $route->update(['status' => 'active', 'sites_published' => true]);
            $routeIds[$role] = $route->id;
        }
        echo json_encode(['domains' => $domains, 'routes' => $routeIds], JSON_THROW_ON_ERROR);
        break;

    case 'keys':
        $pair = sodium_crypto_sign_keypair();
        file_put_contents("$base/signing", base64_encode(sodium_crypto_sign_secretkey($pair)));
        file_put_contents("$base/public", base64_encode(sodium_crypto_sign_publickey($pair))."\n");
        file_put_contents("$base/nats-seed", NatsCredentials::newSeed());
        break;

    case 'nats-config':
        $config = GatewayBus::config() ?? throw new RuntimeException('Private NATS configuration missing');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/nats-worker", GatewayBus::gatewaySeed());
        break;

    case 'ready':
        $bus = app(EngineBus::class);
        $required = ['incus.instance.read', 'incus.instance.ensure', 'ufw.rule.list', 'ufw.ensure_rule',
            'file.read', 'config.apply', 'http.probe', 'discard'];
        requireFact(array_diff($required, $bus->nodeActions(2)) === [], 'Fixture executor capabilities missing');
        break;

    case 'render':
        $sites = app(DevelopmentSiteRepository::class)->all();
        requireFact($sites->where('nodeId', 2)->whereIn('domain', array_values($domains))->count() === 2, 'Fixture routes are not rendered');
        $snapshot = app(NativeRoutePublicationInput::class)->snapshot(Node::query()->findOrFail(2), $sites, true);
        $caddy = $snapshot['caddy']['content'] ?? null;
        requireFact(is_string($caddy) && str_contains($caddy, $domains['clone']) && str_contains($caddy, $domains['sibling']), 'Missing fixture sites');
        echo $caddy;
        break;

    case 'observe':
        requireFact(count($argv) === 8 && ctype_digit($argv[4]) && $argv[4] === $argv[5]
            && $argv[6] === (string) $cloneId && in_array($argv[7], ['php', 'rust'], true), 'Operation identity mismatch');
        $operation = Operation::query()->findOrFail((int) $argv[4]);
        requireFact($operation->kind === 'instance.destroy' && $operation->node_id === 2 && $operation->target_id === $cloneId
            && $operation->operation_version === 1 && $operation->status->value === 'succeeded'
            && ($operation->result['removed'] ?? false) === true
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id), 'Stock engine operation did not succeed');
        $owner = $argv[7];
        requireFact((class_exists(RustInstanceDestroy::class) && RustInstanceDestroy::owns($operation)) === ($owner === 'rust'), 'Operation owner mismatch');

        $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
        $release = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'release')->sole();
        $siblingProbe = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'sibling-2')->sole();
        $published = OperationEngineStep::query()->where('operation_id', $operation->id)->whereNotNull('first_order_expires_ms')
            ->orderBy('id')->get();
        $expected = ['read', 'rules', 'account-2', 'caddyread-2', 'withdraw-2', 'poll-2', 'leaf-2-0', 'leafhome-2-0',
            'stop', 'delete', 'acl', 'relist', 'rule-0', 'discard', 'file-mail', 'file-mirror', 'file-seeding', 'file-base',
            'file-asleep', 'file-cold', 'file-log', 'file-awake', 'file-power'];
        echo json_encode([
            'receipts_matched' => $published->pluck('name')->all() === $expected
                && $published->every(static fn (OperationEngineStep $step): bool => $step->status === 'done' && $step->node_id === 2 && $step->sends > 0),
            'source_survives' => Instance::query()->whereKey($sourceId)->exists() && InstanceRuntime::query()->where('instance_id', $sourceId)->exists(),
            'clone_absent' => ! Instance::query()->whereKey($cloneId)->exists() && ! InstanceRuntime::query()->where('instance_id', $cloneId)->exists(),
            'withdrawal_verified' => ! Route::query()->where('domain', $domains['clone'])->exists() && $removal->route_withdrawn_at !== null,
            'sibling_serves' => Route::query()->where('domain', $domains['sibling'])->where('sites_published', true)->exists()
                && $siblingProbe->status === 'done' && is_string($siblingProbe->output) && str_contains($siblingProbe->output, $domains['sibling']),
            'removal_completed' => $removal->status === InstanceRemovalStatus::Completed,
            'holds_released' => $operation->lock_key === null && $release->status === 'done'
                && ($operation->result['route_hold_released'] ?? false) === true
                && ! DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists()
                && ! DB::table('route_withdrawal_holds')->where('operation_id', $operation->id)->exists(),
        ], JSON_THROW_ON_ERROR);
        break;

    default:
        exit(2);
}
