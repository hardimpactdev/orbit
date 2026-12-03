<?php

declare(strict_types=1);

use App\Domain\Fleet\FleetPublicationLease;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Infrastructure\Caddy\Build\CaddySiteCertificates;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Models\Activity;
use App\Models\Cluster;
use App\Models\ConnServerNode;
use App\Models\GatewayRelease;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use App\Models\WebSocketApp;
use App\Models\WebSocketRuntime;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $action, $suite] = $argv;

if ($action === 'seed-reverb') {
    $gateway = Node::query()->whereHas('roles', static fn ($q) => $q->where('role', 'gateway'))->sole();
    $realtime = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'realtime-gateway',
        'wireguard_ip' => '127.0.0.4',
        'status' => 'active',
        'platform' => 'linux',
        'architecture' => 'x86_64',
        'public_ssh_host' => '127.0.0.4',
        'ssh_host_fingerprint' => 'SHA256:fixture-realtime',
        'ssh_host_key_type' => 'ssh-ed25519',
        'ssh_host_key' => base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('R', 32)),
        'user' => 'orbit',
    ]));
    $realtime->accessibleNodes()->attach($gateway);
    $realtime->roles()->create(['role' => 'websocket', 'status' => 'active']);
    (new WebSocketDnsTarget)->markServing($realtime->id);
    $issued = (new WebSocketAppIssuer)->issue(WebSocketApp::GatewayName);
    WebSocketRuntime::create([
        'id' => (string) Str::uuid(),
        'node_id' => $realtime->id,
        'slot' => 'default',
        'registry_token' => Str::random(64),
        'required' => true,
        'boot_id' => (string) Str::uuid(),
        'epoch' => (new WebSocketRegistry)->version()['epoch'],
        'applied_revision' => 1,
        'state' => 'serving',
        'reported_at' => now(),
    ]);
    echo 'REVERB_APP_ID=', escapeshellarg($issued->app_id), PHP_EOL;
    echo 'REVERB_APP_KEY=', escapeshellarg($issued->key), PHP_EOL;
    echo 'REVERB_APP_SECRET=', escapeshellarg($issued->secret), PHP_EOL;
    exit(0);
}

if ($action === 'seed' && in_array($suite, ['node_roles', 'cluster_router'], true)) {
    $cluster = Cluster::query()->create(['name' => 'demo', 'state' => $suite === 'cluster_router' ? 'inactive' : 'active']);
    $make = static fn (string $name, string $ip, ?int $clusterId = null, string $status = 'active', ?string $lan = null): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name,
            'wireguard_ip' => $ip,
            'lan_ip' => $lan,
            'status' => $status,
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'public_ssh_host' => $ip,
            'ssh_host_fingerprint' => 'SHA256:fixture-'.$name,
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('R', 32)),
            'user' => 'orbit',
            'cluster_id' => $clusterId,
        ])
    );

    $caller = $make('caller', '127.0.0.1');
    $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($caller);

    $target = $make('target', '127.0.0.2', $cluster->id, 'active', '192.0.2.2');
    $neighbor = $make('neighbor', '127.0.0.3');
    $inactive = $make('inactive', '127.0.0.5', null, 'provisioning');
    $target2 = $make('target2', '127.0.0.7', $cluster->id, 'active', '192.0.2.7');
    $swamp = $make('swamp', '127.0.0.8');
    $swamp->roles()->create(['role' => 'swamp', 'status' => 'active']);

    $caller->accessibleNodes()->attach([$target->id, $target2->id, $swamp->id]);

    // Enable the built-in ai-router extension on target and mark its certificate published
    // so both PHP and Rust whole-Node Caddy renders must keep its contributed site block.
    app(AiRouterState::class)->enable(
        nodeId: $target->id,
        cacheConnection: 'redis-fixture',
        routerUrl: 'http://127.0.0.1:8317',
        managementKey: 'fixture-mgmt-key',
        readToken: 'fixture-read-token',
        controlToken: 'fixture-control-token',
    );
    app(CaddySiteCertificates::class)->record($target->id, 'ai-router');

    echo json_encode([
        'cluster_id' => $cluster->id,
        'caller_id' => $caller->id,
        'target_id' => $target->id,
        'target2_id' => $target2->id,
        'neighbor_id' => $neighbor->id,
        'inactive_id' => $inactive->id,
        'swamp_id' => $swamp->id,
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

if ($action === 'settle-router' && $suite === 'cluster_router') {
    $opId = (int) $argv[3];
    $clusterId = (int) $argv[4];
    $nodeId = (int) $argv[5];
    DB::table('operations')->where('id', $opId)->update([
        'status' => 'succeeded',
        'lock_key' => null,
        'updated_at' => now(),
    ]);
    DB::table('route_publication_holds')->where('operation_id', $opId)->delete();
    DB::table('node_roles')->where('cluster_id', $clusterId)->where('role', 'router')->where('node_id', '!=', $nodeId)->delete();
    DB::table('node_roles')->where('cluster_id', $clusterId)->where('role', 'router')->where('node_id', $nodeId)->update([
        'status' => 'active',
        'node_untouched' => 0,
        'updated_at' => now(),
    ]);
    exit(0);
}

if ($action === 'seed' && $suite === 'fleet') {
    $make = static fn (string $name, string $ip, string $status = 'active'): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name,
            'wireguard_ip' => $ip,
            'status' => $status,
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'public_ssh_host' => $ip,
            'ssh_host_fingerprint' => 'SHA256:fixture-'.$name,
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('F', 32)),
            'user' => 'orbit',
        ])
    );

    $caller = $make('caller', '127.0.0.1');
    $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($caller);

    $target = $make('target', '127.0.0.2');
    $target->roles()->create(['role' => 'app-dev', 'status' => 'active']);

    $target2 = $make('target2', '127.0.0.7');
    $target2->roles()->create(['role' => 'ci-runner', 'status' => 'active']);

    $neighbor = $make('neighbor', '127.0.0.3');
    $inactive = $make('inactive', '127.0.0.5', 'provisioning');
    $swamp = $make('swamp', '127.0.0.8');
    $swamp->roles()->create(['role' => 'swamp', 'status' => 'active']);

    $caller->accessibleNodes()->attach([$caller->id, $target->id, $target2->id, $swamp->id]);

    $sha = str_repeat('a', 40);
    GatewayRelease::withoutEvents(static fn (): GatewayRelease => GatewayRelease::query()->create([
        'release_id' => substr($sha, 0, 12),
        'sha' => $sha,
        'trigger' => 'manual',
        'outcome' => 'verified',
        'migrations_ran' => false,
        'retryable' => false,
        'cleanup_paused' => false,
        'phases' => ['verify' => ['version' => $sha]],
        'duration_ms' => 10,
    ]));

    $mgr = ToolManagerRecord::query()->create([
        'node_id' => $target->id,
        'name' => 'conn-server',
        'status' => 'active',
    ]);
    Tool::query()->create([
        'node_id' => $target->id,
        'tool_manager_id' => $mgr->id,
        'package' => 'conn-server',
        'desired_version' => '0.7.0',
        'installed_version' => '0.6.0',
        'status' => 'installed',
        'owned' => true,
    ]);
    ConnServerNode::query()->create([
        'node_id' => $target->id,
        'platform' => 'linux',
        'path' => '/usr/local/lib/conn-server/current',
        'service' => 'conn-server.service',
        'port' => 3111,
        'user' => 'orbit',
        'canary' => true,
        'notify_before_restart' => false,
        'tool_withdrawn' => false,
    ]);

    echo json_encode([
        'caller_id' => $caller->id,
        'target_id' => $target->id,
        'target2_id' => $target2->id,
        'neighbor_id' => $neighbor->id,
        'inactive_id' => $inactive->id,
        'swamp_id' => $swamp->id,
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

if ($action === 'seed' && $suite === 'fleet_peer_dns') {
    $make = static fn (string $name, string $ip, string $status = 'active', ?string $wgPub = null): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name,
            'wireguard_ip' => $ip,
            'wireguard_public_key' => $wgPub,
            'status' => $status,
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'public_ssh_host' => $ip,
            'ssh_host_fingerprint' => 'SHA256:fixture-'.$name,
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('D', 32)),
            'user' => 'orbit',
        ])
    );

    $caller = $make('caller', '127.0.0.1');
    $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($caller);

    $vpn = $make('vpn', '10.44.0.1');
    $vpn->roles()->create(['role' => 'vpn', 'status' => 'active']);

    $target = $make('target', '127.0.0.2', 'active', 'fixture-wg-pubkey-target');
    $target->roles()->create(['role' => 'app-dev', 'status' => 'active']);

    $target2 = $make('target2', '127.0.0.7', 'active', 'fixture-wg-pubkey-target2');
    $target2->roles()->create(['role' => 'app-dev', 'status' => 'active']);

    $unmanaged = $make('unmanaged', '127.0.0.9', 'active', 'fixture-wg-pubkey-unmanaged');
    $unmanaged->roles()->create(['role' => 'agent', 'status' => 'active']);

    $neighbor = $make('neighbor', '127.0.0.3');
    $inactive = $make('inactive', '127.0.0.5', 'provisioning');
    $swamp = $make('swamp', '127.0.0.8');
    $swamp->roles()->create(['role' => 'swamp', 'status' => 'active']);

    $caller->accessibleNodes()->attach([$caller->id, $vpn->id, $target->id, $target2->id, $unmanaged->id, $swamp->id]);

    echo json_encode([
        'caller_id' => $caller->id,
        'target_id' => $target->id,
        'target2_id' => $target2->id,
        'unmanaged_id' => $unmanaged->id,
        'neighbor_id' => $neighbor->id,
        'inactive_id' => $inactive->id,
        'swamp_id' => $swamp->id,
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

if ($action === 'seed' && $suite === 'tool') {
    $make = static fn (string $name, string $ip, string $status = 'active'): Node => Node::withoutEvents(
        static fn (): Node => Node::query()->create([
            'name' => $name,
            'wireguard_ip' => $ip,
            'status' => $status,
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'public_ssh_host' => $ip,
            'ssh_host_fingerprint' => 'SHA256:fixture-'.$name,
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('T', 32)),
            'user' => 'orbit',
        ])
    );

    $caller = $make('caller', '127.0.0.1');
    $caller->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(GatewayServingHost::class)->remember($caller);

    $target = $make('target', '127.0.0.2');
    $target2 = $make('target2', '127.0.0.7');
    $neighbor = $make('neighbor', '127.0.0.3');
    $inactive = $make('inactive', '127.0.0.5', 'provisioning');
    $swamp = $make('swamp', '127.0.0.8');
    $swamp->roles()->create(['role' => 'swamp', 'status' => 'active']);

    $caller->accessibleNodes()->attach([$caller->id, $target->id, $target2->id, $swamp->id]);

    $mgrTarget = ToolManagerRecord::query()->create([
        'node_id' => $target->id,
        'name' => 'apt',
        'status' => 'active',
        'installed_version' => '2.7.14',
    ]);
    ToolManagerRecord::query()->create([
        'node_id' => $target2->id,
        'name' => 'apt',
        'status' => 'active',
        'installed_version' => '2.7.14',
    ]);
    $toolUpdate = Tool::query()->create([
        'node_id' => $target->id,
        'tool_manager_id' => $mgrTarget->id,
        'package' => 'bat',
        'status' => 'installed',
        'installed_version' => '0.24.0',
        'desired_version' => '0.24.0',
        'owned' => true,
    ]);
    $toolRelinquish = Tool::query()->create([
        'node_id' => $target->id,
        'tool_manager_id' => $mgrTarget->id,
        'package' => 'tree',
        'status' => 'installed',
        'installed_version' => '2.1.1',
        'owned' => false,
    ]);

    echo json_encode([
        'caller_id' => $caller->id,
        'target_id' => $target->id,
        'target2_id' => $target2->id,
        'neighbor_id' => $neighbor->id,
        'inactive_id' => $inactive->id,
        'swamp_id' => $swamp->id,
        'tool_update_id' => $toolUpdate->id,
        'tool_relinquish_id' => $toolRelinquish->id,
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

if ($action === 'settle-op') {
    $opId = (int) $argv[3];
    DB::table('operations')->where('id', $opId)->update([
        'status' => 'succeeded',
        'lock_key' => null,
        'updated_at' => now(),
    ]);
    app(FleetPublicationLease::class)->settle(Operation::query()->findOrFail($opId));
    exit(0);
}

if ($action === 'settle-role' && $suite === 'node_roles') {
    $opId = (int) $argv[3];
    $nodeId = (int) $argv[4];
    $role = $argv[5];
    DB::table('operations')->where('id', $opId)->update([
        'status' => 'succeeded',
        'lock_key' => null,
        'updated_at' => now(),
    ]);
    DB::table('route_publication_holds')->where('operation_id', $opId)->delete();
    DB::table('node_roles')->where('node_id', $nodeId)->where('role', $role)->update([
        'status' => 'active',
        'node_untouched' => 0,
        'updated_at' => now(),
    ]);
    exit(0);
}

if ($action === 'observe') {
    $operations = Operation::query()->orderBy('id')->get()->map(static function (Operation $op): array {
        $input = is_array($op->input) ? $op->input : [];
        $caddies = [];
        $extract = static function (mixed $pubs, string $prefix) use (&$caddies): void {
            if (! is_array($pubs)) {
                return;
            }
            foreach ($pubs as $entry) {
                if (! is_array($entry)) {
                    continue;
                }
                $after = $entry['after']['caddy'] ?? null;
                if (is_array($after) && is_string($after['content'] ?? null)) {
                    $caddies[$prefix.':'.$entry['node_id']] = [
                        'sha256' => $after['sha256'] ?? null,
                        'content' => $after['content'],
                    ];
                }
            }
        };
        $extract($input['native_role']['publications'] ?? null, 'native_role');
        $extract($input['intent']['publications'] ?? null, 'intent');
        $extract($input['intent']['ingress']['publications'] ?? null, 'ingress');
        $extract($input['intent']['source']['publications'] ?? null, 'source');
        if (is_array($input['renders'] ?? null)) {
            foreach ($input['renders'] as $nodeKey => $renderRow) {
                if (! is_array($renderRow)) {
                    continue;
                }
                foreach (['before' => 'before', 'prepared' => 'prepared', 'caddy' => 'after'] as $field => $label) {
                    if (is_string($renderRow[$field] ?? null)) {
                        $caddies["render:{$nodeKey}:{$label}"] = [
                            'sha256' => hash('sha256', $renderRow[$field]),
                            'content' => $renderRow[$field],
                        ];
                    }
                }
            }
        }
        if (is_array($input['cluster_router_plan'] ?? null)) {
            foreach (['publish', 'retire', 'restore'] as $phase) {
                $entries = $input['cluster_router_plan'][$phase]['caddy'] ?? null;
                if (! is_array($entries)) {
                    continue;
                }
                foreach ($entries as $entry) {
                    if (is_array($entry) && is_string($entry['content'] ?? null)) {
                        $caddies["plan:{$phase}:{$entry['node_id']}"] = [
                            'sha256' => hash('sha256', $entry['content']),
                            'content' => $entry['content'],
                        ];
                    }
                }
            }
        }

        return [
            'id' => $op->id,
            'kind' => $op->kind,
            'status' => $op->status->value,
            'sequence' => $op->sequence,
            'target_type' => $op->target_type,
            'target_id' => $op->target_id,
            'node_id' => $op->node_id,
            'lock_key' => $op->lock_key,
            'caddies' => $caddies,
        ];
    })->all();

    $activities = Activity::query()->where('log_name', 'commands')->orderBy('id')->get()->map(static fn (Activity $a): array => [
        'id' => $a->id,
        'request_id' => $a->request_id,
        'command' => $a->command,
        'status' => $a->status,
        'error_code' => $a->error_code,
        'caller_node_id' => $a->caller_node_id,
        'target_node_id' => $a->target_node_id,
    ])->all();

    $roles = NodeRole::query()->orderBy('id')->get()->map(static fn (NodeRole $r): array => [
        'node_id' => $r->node_id,
        'role' => $r->role->value,
        'status' => $r->status->value,
    ])->all();

    echo json_encode([
        'operations' => $operations,
        'activities' => $activities,
        'roles' => $roles,
        'starts' => DB::table('rust_firewall_starts')->pluck('operation_id')->all(),
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

fwrite(STDERR, "Unsupported action/suite: {$action} {$suite}\n");
exit(2);
