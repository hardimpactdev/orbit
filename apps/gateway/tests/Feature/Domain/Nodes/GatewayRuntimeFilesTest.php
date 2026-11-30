<?php

declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Domain\Nodes\GatewayPrivateDnsInput;
use App\Domain\Nodes\GatewayPrivateDnsState;
use App\Domain\Nodes\GatewayRuntimeFiles;
use App\Domain\Nodes\NativeNodeRoleAddInput;
use App\Domain\Nodes\NativeNodeRoleRemovalInput;
use App\Domain\Nodes\NativeNodeRoleRuntimeInput;
use App\Domain\Nodes\NodeConvergePhaseDigest;
use App\Domain\Nodes\NodeDesiredConvergeInput;
use App\Domain\Nodes\NodeRoleDirectInput;
use App\Domain\Nodes\NodeRoleRemovalProjection;
use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Nodes\NodePrivateDnsListenerFootprint;
use App\Infrastructure\Nodes\NodeRoleServiceCatalog;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

it('converges the Gateway runtime with the gateway role and retires the release unit and the start hook', function (): void {
    config(['orbit.gateway_checkout' => '/home/orbit/orbit/apps/gateway', 'orbit.home' => '/home/orbit/.orbit', 'orbit.hibernation.sweep_seconds' => 600]);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $role = $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $operation = Operation::query()->create(['kind' => 'node.role_converge', 'target_type' => 'node', 'target_id' => $node->id, 'node_id' => $node->id,
        'status' => 'running', 'input' => [], 'triggered_by' => 'test']);

    $runtime = app(NativeNodeRoleRuntimeInput::class)->capture($node, $role, ['gateway_dns' => null, 'runtime' => null], $operation)['intent'];
    $files = collect($runtime['files'])->keyBy('path');

    expect($runtime['gateway'])->toBe(['pool' => GatewayRuntimeFiles::Pool, 'release_units' => GatewayRuntimeFiles::ReleaseUnits, 'account' => 'orbit',
        'environment' => GatewayReleaseLayout::fromConfig()->sharedPath().'/gateway.env',
        'retired_settings' => ['ORBIT_TASK_VMS_UPCLOUD_TOKEN_FILE', 'ORBIT_TASK_VMS_UPCLOUD_MAX_VMS', 'ORBIT_TASK_VMS_UPCLOUD_PLAN', 'ORBIT_TASK_VMS_UPCLOUD_DISK_GB',
            'ORBIT_SWAMP_DIRECT_WRITERS', 'ORBIT_TASK_VMS_ENABLED', 'ORBIT_TASK_VMS_CONTAINER_PLACEMENT', 'ORBIT_TASK_VMS_DEV_CLUSTER_ID',
            'ORBIT_TASK_VMS_WIREGUARD_RANGE', 'ORBIT_TASK_VMS_SWAMP_HOST', 'ORBIT_TASK_VMS_MEDIUM_PROJECTS', 'ORBIT_TASK_VMS_LARGE_PROJECTS',
            'ORBIT_TASK_VMS_PI_ARTIFACT_PATH', 'ORBIT_TASK_VMS_PI_ARTIFACT_SHA256', 'ORBIT_TASK_VMS_PI_MODELS', 'ORBIT_TASK_VMS_INCUS_HOSTS', 'ORBIT_TASK_VMS_TOPOLOGY_PATHS',
            'ORBIT_PI_PORT', 'ORBIT_SWAMP_PROOF_CLUB_API_KEY'],
        'tmpfiles' => '/etc/tmpfiles.d/orbit-gateway.conf', 'retired_host_units' => ['/etc/systemd/system/orbit-gateway-engine.service',
            '/etc/systemd/system/orbit-fleet-converge.service', '/etc/systemd/system/orbit-fleet-converge.timer']])
        ->and($files['/etc/tmpfiles.d/orbit-gateway.conf'])->toMatchArray(['ensure' => 'present', 'owner' => 'root', 'group' => 'root', 'mode' => '0644'])
        ->and($files['/etc/tmpfiles.d/orbit-gateway.conf']['content'])->toEndWith("\nd /run/orbit 0755 orbit orbit -\n")
        ->and($files[GatewayRuntimeFiles::Pool]['content'])->toContain("[orbit-gateway]\n", "chdir = /home/orbit/orbit/apps/gateway\n", "env[ORBIT_HOME] = /home/orbit/.orbit\n")
        ->and($files['/etc/systemd/system/orbit-runtime-hibernator.service']['content'])->toContain("ExecStart=\"/usr/bin/php8.5\" \"/home/orbit/orbit/apps/gateway/artisan\" \"orbit:runtime-hibernator\"\n")
        ->and($files['/etc/systemd/journald.conf.d/orbit-retention.conf']['content'])->toContain("SystemMaxUse=256M\nSystemKeepFree=1024M\n")
        ->and($files->filter(static fn (array $file): bool => $file['ensure'] === 'absent')->keys()->all())->toBe([
            '/etc/systemd/system/orbit-gateway-schedule.service', '/etc/systemd/system/orbit-gateway-release.timer', '/etc/systemd/system/orbit-gateway-release.service',
            '/etc/systemd/system/orbit-gateway-release-run@.service', '/etc/systemd/system/php8.5-fpm.service.d/orbit-document-cleanup.conf',
            '/etc/orbit/php-fpm-start-hooks'])
        ->and(array_column($runtime['directories'], 'path'))->toBe(['/etc/systemd/journald.conf.d', '/etc/systemd/system/logrotate.timer.d'])
        ->and(array_column($runtime['units'], 'name'))->toBe(['orbit-agent-view.service', 'orbit-gateway-scheduler.timer', 'orbit-gateway-scheduler.service', 'orbit-runtime-hibernator.timer'])
        ->and($runtime['units'][3]['unit'])->toContain("OnUnitActiveSec=600s\n");
});

it('escapes configured paths in the units and the logrotate rule as the agent wrote them', function (): void {
    config(['orbit.gateway_checkout' => '/srv/orbit 50%/orbit/apps/gateway', 'orbit.home' => '/srv/Orbit "State"']);
    $runtime = app(GatewayRuntimeFiles::class)->render();
    $files = collect($runtime['files'])->keyBy('path');

    expect($runtime['units'][0]['unit'])->toContain(
        "WorkingDirectory=/srv/orbit\\x2050%%/orbit/apps/gateway\n",
        "Environment=ORBIT_HOME=/srv/Orbit\\x20\\x22State\\x22\n",
        "ExecStart=\"/usr/bin/php8.5\" \"/srv/orbit 50%%/orbit/apps/gateway/artisan\" \"orbit:agent-view\"\n",
    )->and($files['/etc/logrotate.d/orbit-gateway']['content'])->toContain("\"/srv/orbit 50%/orbit/apps/gateway/storage/logs/laravel.log\" {\n");
});

it('renders the scheduler as a timer and a oneshot schedule:run, the same unit the release containers install', function (): void {
    config(['orbit.gateway_checkout' => '/home/orbit/orbit/apps/gateway', 'orbit.home' => '/home/orbit/.orbit']);
    $units = collect(app(GatewayRuntimeFiles::class)->recorder())->keyBy('name');
    $timer = $units['orbit-gateway-scheduler.timer']['unit'];
    $service = $units['orbit-gateway-scheduler.service']['unit'];
    $container = static fn (string $name): string => (string) file_get_contents(base_path('../../swamp/ansible/files/gateway-web/'.$name));
    $directives = static fn (string $unit): array => array_values(array_filter(explode("\n", $unit), static fn (string $line): bool => $line !== '' && ! str_starts_with($line, '#')));

    // On the minute, on time, with no catch-up burst after a pause; one run at a time, as the app user.
    expect($timer)->toContain("OnCalendar=*-*-* *:*:00\n", "AccuracySec=1s\n", "RandomizedDelaySec=0\n", "Persistent=false\n",
        "Unit=orbit-gateway-scheduler.service\n", "WantedBy=timers.target\n")
        ->and($service)->toContain("Type=oneshot\n", "User=orbit\n", "Environment=ORBIT_HOME=/home/orbit/.orbit\n",
            "ExecStart=\"/usr/bin/php8.5\" \"/home/orbit/orbit/apps/gateway/artisan\" \"schedule:run\"\n",
            "ExecCondition=/bin/sh -c 'test ! -e /home/orbit/.orbit/gateway-containers.json || test \"$$(jq -r \".old // empty\" /home/orbit/.orbit/gateway-containers.json)\" != \"$$(cat /home/orbit/orbit/REVISION 2>/dev/null)\"'\n")
        ->and($service)->not->toContain('[Install]')->not->toContain('Restart=')->not->toContain('schedule:work')
        ->and($units['orbit-gateway-scheduler.service'])->toHaveKey('start', false)
        ->and($units['orbit-gateway-scheduler.timer'])->not->toHaveKey('start')
        // The container's units differ only in where PHP comes from.
        ->and($directives($container('orbit-gateway-scheduler.timer')))->toBe($directives($timer))
        ->and(str_replace(['"/usr/bin/php8.5" "/home/orbit/orbit/apps/gateway/artisan" "schedule:run"'],
            ['/opt/orbit-runtime/current/php/8.5/bin/php /home/orbit/orbit/apps/gateway/artisan schedule:run'], implode("\n", $directives($service))))
        ->toBe(implode("\n", $directives($container('orbit-gateway-scheduler.service'))));
});

it('runs the scheduler and, with a queue, Horizon as units unless the Node has the Horizon Process', function (): void {
    config(['orbit.gateway_checkout' => '/home/orbit/orbit/apps/gateway', 'orbit.home' => '/home/orbit/.orbit', 'orbit.hibernation.sweep_seconds' => 600]);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $names = static fn (): array => array_column(app(GatewayRuntimeFiles::class)->render($node)['units'], 'name');

    expect($names())->not->toContain('orbit-gateway-horizon.service')
        ->and($names())->toContain('orbit-gateway-scheduler.timer', 'orbit-gateway-scheduler.service');

    config(['orbit.gateway_queue.connection' => 'gateway-queue']);
    $units = collect(app(GatewayRuntimeFiles::class)->render($node)['units'])->keyBy('name');

    expect($units['orbit-gateway-horizon.service']['unit'])->toContain("After=network-online.target valkey-server.service\n", "ExecStart=\"/usr/bin/php8.5\" \"/home/orbit/orbit/apps/gateway/artisan\" \"horizon\"\n", "Restart=always\n",
        "KillMode=mixed\nKillSignal=SIGTERM\nSendSIGKILL=no\nTimeoutStopSec=")
        ->and($units['orbit-gateway-horizon.service']['unit'])->not->toContain('RuntimeDirectory');

    foreach (['horizon', 'schedule-work'] as $name) {
        Process::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id, 'name' => $name, 'runtime' => 'systemd', 'runtime_config' => ['command' => ['true']]]);
    }

    expect($names())->toBe(['orbit-agent-view.service', 'orbit-gateway-scheduler.timer', 'orbit-gateway-scheduler.service', 'orbit-runtime-hibernator.timer']);
});

it('captures the shared local DNS listener and Gateway catalog before resolver routing', function (?LifecycleStatus $vpnStatus): void {
    $address = '10.45.0.1';
    config(['orbit.gateway_checkout' => '/home/orbit/orbit/apps/gateway', 'orbit.home' => '/home/orbit/.orbit']);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => $address,
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $role = $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    if ($vpnStatus !== null) {
        $node->roles()->create(['role' => RoleName::Vpn, 'status' => $vpnStatus]);
    }
    $operation = Operation::query()->create(['kind' => 'node.role_converge', 'target_type' => 'node', 'target_id' => $node->id, 'node_id' => $node->id,
        'status' => 'running', 'input' => [], 'triggered_by' => 'test']);

    $node->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Active]);

    $dns = app(NativeNodeRoleRuntimeInput::class)->capture($node, $role, ['gateway_dns' => app(GatewayPrivateDnsInput::class)->capture($node), 'runtime' => null], $operation)['intent']['gateway_dns'];
    expect($dns)->toHaveKey('listener');
    $listener = $dns['listener'];
    $catalog = json_decode($listener['catalog'], true, flags: JSON_THROW_ON_ERROR);

    expect($dns['unit'])->toContain("ExecStart=/usr/bin/resolvectl dns orbit {$address}\n", 'ConditionPathExists=!/etc/wireguard/orbit.dns-link');
    expect($catalog['records']['gateway.orbit'])->toBe($address);
    expect($catalog['records']['reverb.orbit'])->toBe($address);
    expect($listener['catalog_sha256'])->toBe(hash('sha256', $listener['catalog']))
        ->and($listener['address'])->toBe($address)
        ->and($listener['socket'])->toContain("ListenDatagram={$address}:53\n", "ListenStream={$address}:53\n")
        ->and($listener['service'])->toContain('Sockets=orbit-private-dns.socket', '"--catalog=/var/lib/orbit/private-dns/catalog.json"',
            '"--upstream=127.0.0.55:53"')
        ->and(array_column($listener['files'], 'path'))->toContain($listener['release'].'/serve.php');

    if ($vpnStatus !== null) {
        $footprint = app(NodePrivateDnsListenerFootprint::class)->input($node);
        expect($listener['service'])->toBe($footprint['service'])
            ->and($listener['socket'])->toBe($footprint['socket']);
    }
})->with([
    'nested fleet without a VPN Node' => [null],
    'stock Gateway before its first VPN publication' => [LifecycleStatus::Provisioning],
    'active colocated VPN keeps the same listener owner' => [LifecycleStatus::Active],
]);

it('withdraws the Gateway listener only when no colocated VPN needs it', function (bool $vpn, bool $separate, bool $owned): void {
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $role = $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Removing]);
    $node->roles()->create(['role' => RoleName::Swamp, 'status' => LifecycleStatus::Active]);
    if ($vpn) {
        $node->roles()->create(['role' => RoleName::Vpn, 'status' => LifecycleStatus::Active]);
    }
    if ($separate) {
        $resolver = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'vpn', 'status' => LifecycleStatus::Active, 'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '192.0.2.1', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture']));
        $resolver->roles()->create(['role' => RoleName::Vpn, 'status' => LifecycleStatus::Active]);
    }
    if ($owned) {
        app(GatewayPrivateDnsState::class)->claim($node->id, ['gateway_dns' => ['listener' => []]]);
    }
    $capture = app(NativeNodeRoleRemovalInput::class);
    $before = $capture->publications($node, RoleName::Gateway);
    $plan = $capture->capture($node, $role, $before);

    $units = array_column(array_column($plan['stop_units'], 'input'), 'unit');
    expect($units)->toBe(($vpn || ! $owned) ? ['orbit-gateway-dns.service'] : ['orbit-gateway-dns.service', 'orbit-private-dns.socket', 'orbit-private-dns.service']);
    expect(array_column(array_column($plan['remove_units'], 'input'), 'unit'))->toBe($units);
    $ownedFiles = array_values(array_filter(array_column($plan['files'], 'path'), static fn (string $path): bool => str_starts_with($path, '/var/lib/orbit/private-dns/')));
    $ownedDirectories = array_values(array_filter(array_column($plan['directories'], 'path'), static fn (string $path): bool => str_starts_with($path, '/var/lib/orbit/private-dns/')));
    expect($ownedFiles)->toBe(($vpn || ! $owned) ? [] : ['/var/lib/orbit/private-dns/catalog.json', '/var/lib/orbit/private-dns/catalog.json.loaded']);
    expect($ownedDirectories)->toBe(($vpn || ! $owned) ? [] : ['/var/lib/orbit/private-dns/releases']);
    NodeRoleRemovalProjection::recordCleanup(['node_id' => $node->id, 'role' => 'gateway']);
    expect(app(GatewayPrivateDnsState::class)->owned($node->id))->toBeFalse();
})->with(['Gateway-only' => [false, false, true], 'Gateway and VPN' => [true, false, true],
    'production Gateway with separate VPN' => [false, true, false], 'owned listener with a newly enrolled VPN' => [false, true, true]]);

it('captures Gateway DNS without a configured DNS server or a separate VPN Node', function (): void {
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.45.0.1',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $role = $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $node->roles()->create(['role' => RoleName::Swamp, 'status' => LifecycleStatus::Active]);

    $snapshot = app(NodeRoleDirectInput::class)->capture($node, $role, false);

    expect($snapshot['gateway_dns'])->toMatchArray(['operation' => 'converge', 'address' => '10.45.0.1', 'domain' => 'orbit'])
        ->toHaveKey('listener');
});

it('adds zero packages to the captured Gateway recipe and role inputs when local DNS is selected', function (bool $converge): void {
    config(['swamp.address' => 'swamp.orbit', 'swamp.ca_path' => '/fixture/ca.pem', 'swamp.run_token' => 'fixture',
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    app()->instance(LeafCertificateSigner::class, new class implements LeafCertificateSigner
    {
        public function rootCertificate(): string
        {
            return "fixture root\n";
        }
    });
    $frame = null;
    $socket = Mockery::mock(WebSocketClient::class);
    $socket->shouldReceive('connect', 'close')->andReturnNull();
    $socket->shouldReceive('isConnected')->andReturnTrue();
    $socket->shouldReceive('send')->andReturnUsing(function (array $sent) use (&$frame): void {
        $frame = $sent;
    });
    $socket->shouldReceive('receive')->andReturnUsing(static function () use (&$frame): array {
        if (! isset($frame['id'], $frame['payload']['vaultName'], $frame['payload']['key'])) {
            throw new LogicException('The fixture expects a vault.put frame before its response.');
        }

        return [['type' => 'vault.put', 'id' => $frame['id'], 'payload' => ['data' => ['vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
    });
    app()->instance(WebSocketClient::class, $socket);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.45.0.1',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture', 'agent_secret_hash' => str_repeat('a', 64),
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $assignment = $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $node->roles()->create(['role' => RoleName::Swamp, 'status' => LifecycleStatus::Active]);
    $vpn = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'vpn', 'public_ssh_host' => '192.0.2.1', 'wireguard_ip' => '10.45.0.2',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $vpn->roles()->create(['role' => RoleName::Vpn, 'status' => LifecycleStatus::Active]);
    $operation = Operation::query()->create(['kind' => 'node.converge', 'target_type' => 'node', 'target_id' => $node->id, 'node_id' => $node->id,
        'status' => 'running', 'input' => [], 'triggered_by' => 'test']);
    $roleCapture = fn (): array => app(NativeNodeRoleAddInput::class)->capture($node, $assignment, app(NodeRoleDirectInput::class)->capture($node, $assignment, false), [], $operation, $converge)['intent'];
    $roleWithout = $roleCapture();
    $capture = app(NodeDesiredConvergeInput::class);
    $without = $capture->capture($node, ['gateway'], false, $operation, null)['intent'];
    expect($without)->not->toHaveKey('playbook');
    $vpn->roles()->delete();
    $with = $capture->capture($node, ['gateway'], false, $operation, null)['intent'];
    $roleWith = $roleCapture();
    expect($with['playbook'])->toBe('operation-node-converge-local-dns.yml');
    expect($with['recipe'])->toBe($without['recipe']);
    expect($roleWith['packages'])->toBe($roleWithout['packages']);
    expect($with)->toHaveKey('roles.0.packages', $roleWithout['packages']);
    expect($without)->toHaveKey('roles.0.packages', $roleWithout['packages']);
})->with(['role add' => false, 'role converge' => true]);

it('pins the production Gateway runtime and Ansible input digests', function (LifecycleStatus $vpnNodeStatus, LifecycleStatus $vpnRoleStatus): void {
    config(['orbit.gateway_checkout' => '/home/orbit/orbit/apps/gateway', 'orbit.home' => '/home/orbit/.orbit',
        'orbit.hibernation.sweep_seconds' => 600, 'orbit.gateway_queue.connection' => null,
        'swamp.address' => 'swamp.orbit', 'swamp.ca_path' => '/fixture/ca.pem', 'swamp.run_token' => 'fixture',
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    $this->mock(LeafCertificateSigner::class, fn ($mock) => $mock->shouldReceive('rootCertificate')->andReturn("fixture root\n"));
    $frame = null;
    $socket = Mockery::mock(WebSocketClient::class);
    $socket->shouldReceive('connect', 'close')->andReturnNull();
    $socket->shouldReceive('isConnected')->andReturnTrue();
    $socket->shouldReceive('send')->andReturnUsing(function (array $sent) use (&$frame): void {
        $frame = $sent;
    });
    $socket->shouldReceive('receive')->andReturnUsing(static function () use (&$frame): array {
        return [['type' => 'vault.put', 'id' => $frame['id'], 'payload' => ['data' => ['vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
    });
    app()->instance(WebSocketClient::class, $socket);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['id' => 14, 'name' => 'gateway', 'public_ssh_host' => '94.237.46.255', 'wireguard_ip' => '10.44.0.2',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'gateway-fixture', 'agent_secret_hash' => str_repeat('a', 64),
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $node->roles()->create(['id' => 1, 'role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $vpn = Node::withoutEvents(static fn (): Node => Node::query()->create(['id' => 1, 'name' => 'vpn', 'public_ssh_host' => '94.237.124.160', 'wireguard_ip' => '10.44.0.1',
        'user' => 'orbit', 'status' => $vpnNodeStatus, 'platform' => 'linux', 'architecture' => 'x86_64', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'vpn-fixture']));
    $vpn->roles()->create(['id' => 2, 'role' => RoleName::Vpn, 'status' => $vpnRoleStatus]);
    $control = Node::withoutEvents(static fn (): Node => Node::query()->create(['id' => 209, 'name' => 'swamp', 'public_ssh_host' => '80.47.233.206', 'wireguard_ip' => '10.44.0.15',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $control->roles()->create(['id' => 3, 'role' => RoleName::Swamp, 'status' => LifecycleStatus::Active]);
    $operation = Operation::query()->create(['id' => 701, 'kind' => 'node.converge', 'target_type' => 'node', 'target_id' => $node->id, 'node_id' => $node->id,
        'status' => 'running', 'input' => [], 'triggered_by' => 'test']);

    $capture = app(NodeDesiredConvergeInput::class)->capture($node, ['gateway'], false, $operation, null);
    $role = $capture['intent']['roles'][0];
    $folder = TestOrbitHome::scratch('production-gateway-equality');
    mkdir($folder, 0700, true);
    file_put_contents($folder.'/intent.json', json_encode(app(NodeConvergePhaseDigest::class)->stamp($capture['intent'], []), JSON_THROW_ON_ERROR));
    file_put_contents($folder.'/plans.json', '{}');
    $materializer = new Symfony\Component\Process\Process(['deno', 'eval',
        'import { convergeInput } from '.json_encode('file://'.base_path('../../swamp/extensions/behaviors/operations/ansible-input/converge_input.ts'), JSON_THROW_ON_ERROR).'; await convergeInput(Deno.args[0], 701, Deno.args[1], "/fixture/converge_tool.ts", []);',
        $folder, base_path('../../swamp/ansible/build_vars.py')]);
    $materializer->mustRun();
    $hash = static fn (mixed $value): string => hash('sha256', json_encode($value, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    $actual = ['runtime_sha256' => $hash($role['runtime']), 'role_sha256' => $hash($role),
        'recipe_sha256' => hash('sha256', $capture['intent']['recipe']), 'converge_sha256' => $hash($capture),
        'ansible_vars_sha256' => hash_file('sha256', $folder.'/vars.yml'),
        'role_ansible_vars_sha256' => hash_file('sha256', $folder.'/role-'.$role['assignment_id'].'/vars.yml'),
        'gateway_dns' => $role['runtime']['gateway_dns']];
    if (is_string($evidence = getenv('ORBIT_DNS_EQUALITY_EVIDENCE')) && $evidence !== '') {
        file_put_contents($evidence.'-'.$vpnNodeStatus->value.'-'.$vpnRoleStatus->value.'.json', json_encode($actual, JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES)."\n");
    }
    $golden = json_decode(file_get_contents(base_path('tests/Fixtures/production-gateway-converge-main.json')), true, flags: JSON_THROW_ON_ERROR);
    expect($actual)->toBe($golden['vpn_states'][$vpnNodeStatus->value.'/'.$vpnRoleStatus->value]);
    expect($capture['intent'])->not->toHaveKey('playbook');
    Node::withoutEvents(fn (): bool => $vpn->update(['status' => LifecycleStatus::Active]));
    $vpn->roles()->delete();
    $local = app(NodeDesiredConvergeInput::class)->capture($node, ['gateway'], false, $operation, null);
    expect($local['intent']['playbook'])->toBe('operation-node-converge-local-dns.yml')
        ->and($local['intent']['roles'][0]['playbook'])->toBe('operation-node-role-add-local-dns.yml');
    app(GatewayPrivateDnsState::class)->claim($node->id, $local['intent']['roles'][0]['runtime']);
    $vpn->roles()->create(['role' => RoleName::Vpn, 'status' => LifecycleStatus::Active]);
    $withdraw = app(NodeDesiredConvergeInput::class)->capture($node, ['gateway'], false, $operation, null);
    expect($withdraw['intent']['playbook'])->toBe('operation-node-converge-local-dns.yml')
        ->and($withdraw['intent']['roles'][0]['runtime']['gateway_dns'])->toHaveKey('withdraw');
})->with([
    'healthy VPN owner' => [LifecycleStatus::Active, LifecycleStatus::Active],
    'failed VPN Node' => [LifecycleStatus::Failed, LifecycleStatus::Active],
    'removing VPN Node' => [LifecycleStatus::Removing, LifecycleStatus::Active],
    'provisioning VPN Node' => [LifecycleStatus::Provisioning, LifecycleStatus::Active],
    'failed VPN role' => [LifecycleStatus::Active, LifecycleStatus::Failed],
    'removing VPN role' => [LifecycleStatus::Active, LifecycleStatus::Removing],
    'provisioning VPN role' => [LifecycleStatus::Active, LifecycleStatus::Provisioning],
])->group('gateway-runtime-pin');

it('moves only the serving Gateway runtime and keeps FPM through its first host rollback', function (): void {
    $base = TestOrbitHome::scratch('gateway-release-host');
    mkdir($base.'/.orbit', 0700, true);
    config(['orbit.gateway_checkout' => $base.'/orbit/apps/gateway']);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $process = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'horizon', 'runtime' => 'systemd',
        'desired_state' => 'running', 'working_directory' => '/home/orbit/orbit/apps/gateway', 'runtime_config' => ['command' => ['php', 'artisan', 'horizon']]]);
    $other = $node->replicate()->forceFill(['name' => 'other', 'wireguard_ip' => '10.44.0.3', 'public_ssh_host' => '192.0.2.3']);
    $other->saveQuietly();
    $write = fn (?string $old, bool $retired = false) => file_put_contents($base.'/.orbit/gateway-containers.json', json_encode(
        ['version' => 1, 'live' => str_repeat('a', 40), 'old' => $old, 'host_retired' => $retired], JSON_THROW_ON_ERROR));
    $write(null);
    $files = static fn (): array => array_column(app(GatewayRuntimeFiles::class)->render($node)['files'], 'ensure', 'path');
    $vpnPackages = static fn (): array => array_column(app(NativeNodeRoleAddInput::class)->nodeResources($node, RoleName::Vpn)['php_packages'], 'name');
    expect($files())->not->toHaveKey(GatewayRuntimeFiles::Pool)
        ->and(app(GatewayRuntimeFiles::class)->render($node)['units'])->toBe([])
        ->and(GatewayReleaseHost::target($node))->toBe(['project' => 'orbit-releases', 'name' => 'gateway-'.str_repeat('a', 12), 'release' => str_repeat('a', 40)])
        ->and(GatewayReleaseHost::target($other))->toBeNull()
        ->and(app(NodeRoleServiceCatalog::class)->forRole(RoleName::Gateway, $node))->toBe(['caddy', 'incus'])
        ->and(app(ProcessOperationAdmission::class)->inputFor($process, 'start')['container'])->toBe(GatewayReleaseHost::target($node))
        ->and(GatewayReleaseHost::retiredFpm($node))->toBeFalse();
    $write(str_repeat('b', 40));
    expect($files())->not->toHaveKey(GatewayRuntimeFiles::Pool)
        ->and(GatewayReleaseHost::retiredFpm($node))->toBeFalse()
        ->and($vpnPackages())->toContain('php8.5-fpm');
    $write(str_repeat('b', 40), true);
    expect($files()[GatewayRuntimeFiles::Pool])->toBe('absent')
        ->and($files()['/etc/systemd/system/orbit-process-'.$process->id.'-horizon.service'])->toBe('absent')
        ->and($files()['/etc/systemd/system/orbit-gateway-scheduler.timer'])->toBe('absent')
        ->and($files()['/etc/systemd/system/orbit-gateway-schedule.service'])->toBe('absent')
        ->and(GatewayReleaseHost::retiredFpm($node))->toBeTrue()
        ->and($vpnPackages())->not->toContain('php8.5-fpm');
    // The fleet converge units go. The host engine consumer stays until a release handover moved it into live.
    $retiredUnits = static fn (): array => array_intersect_key($files(), array_flip(['/etc/systemd/system/orbit-gateway-engine.service',
        '/etc/systemd/system/orbit-fleet-converge.service', '/etc/systemd/system/orbit-fleet-converge.timer']));
    expect($retiredUnits())->toBe(['/etc/systemd/system/orbit-fleet-converge.service' => 'absent', '/etc/systemd/system/orbit-fleet-converge.timer' => 'absent'])
        ->and(app(GatewayRuntimeFiles::class)->render($node)['units'])->toBe([]);
    file_put_contents($base.'/.orbit/gateway-containers.json', json_encode(['version' => 1, 'live' => str_repeat('a', 40), 'old' => str_repeat('b', 40),
        'host_retired' => true, 'engine' => 'container'], JSON_THROW_ON_ERROR));
    expect($retiredUnits())->toBe(array_fill_keys(['/etc/systemd/system/orbit-gateway-engine.service', '/etc/systemd/system/orbit-fleet-converge.service',
        '/etc/systemd/system/orbit-fleet-converge.timer'], 'absent'));
    // The bus server stays on the host for the containers.
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    expect(array_column(app(GatewayRuntimeFiles::class)->render($node)['units'], 'name'))->toBe(['nats-server.service']);
    config(['orbit.engine.nats.seed' => null]);
    $node->roles()->create(['role' => RoleName::AppProd, 'status' => LifecycleStatus::Active]);
    expect(GatewayReleaseHost::retiredFpm($node))->toBeFalse()
        ->and($vpnPackages())->toContain('php8.5-fpm');
});

it('refuses unsupported Gateway workload names and stale Horizon receipts before a move', function (string $command, string $name): void {
    $checkout = '/home/orbit/orbit/apps/gateway';
    config(['orbit.gateway_checkout' => $checkout]);
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    $process = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'custom-worker', 'runtime' => 'systemd',
        'desired_state' => 'stopped', 'working_directory' => $checkout, 'runtime_config' => ['command' => ['/usr/bin/php8.5', 'artisan', $command]]]);
    if ($name === 'schedule-work') {
        // The scheduler is the Gateway's timer: a Process that runs schedule:work blocks the move under any name.
        foreach (['custom-worker', 'schedule-work'] as $each) {
            $process->update(['name' => $each]);
            expect(GatewayReleaseHost::initialWorkloadProblem())->toContain("Process {$process->id} [{$each}] runs schedule:work", 'destroy the Process');
        }

        return;
    }
    expect(GatewayReleaseHost::initialWorkloadProblem())->toContain("Process {$process->id} [custom-worker]", "Recreate it as [{$name}]");
    $process->update(['name' => $name]);
    $current = $name === 'horizon' ? "orbit-process-{$process->id}-horizon.service" : '';
    expect(GatewayReleaseHost::initialWorkloadProblem($current))->toBeNull()
        ->and(GatewayReleaseHost::initialWorkloadProblem('orbit-process-999-custom-worker.service'))->toContain('Verify a host release');
})->with([['horizon', 'horizon'], ['schedule:work', 'schedule-work']]);
