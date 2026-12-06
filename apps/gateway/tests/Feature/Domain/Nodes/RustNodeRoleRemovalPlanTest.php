<?php

declare(strict_types=1);

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RustNodeRoleRemoval;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Node;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Http;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

const ROLE_REMOVE_ACTIONS = [
    'config.apply', 'directory.discard', 'docker.container.ensure', 'docker.volume.ensure', 'file.ensure', 'incus.acl.ensure',
    'incus.listener.ensure', 'incus.network.ensure', 'incus.project.ensure', 'resolved.link.ensure', 'systemd.manager.ensure',
    'systemd.unit.ensure', 'systemd.unit.restart', 'ufw.ensure_rule', 'ufw.rule.list',
];

const ROLE_REMOVE_FEATURES = ['docker.volume.ensure_unlabelled', 'resolved.link.ensure_revert', 'ufw.ensure_rule_tuple'];

beforeEach(function (): void {
    $database = TestOrbitHome::scratch('role-remove-plan.sqlite');
    File::ensureDirectoryExists(dirname($database));
    touch($database);
    config([
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())),
    ]);
    DB::connection()->setDatabaseName($database);
    $store = stat($database);
    Http::fake(['*/engine/local-plans' => Http::response([
        'plans' => ['node.role_remove.r1'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
    ])]);
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->departing = $node('departing', '10.44.0.2');
    $this->router = $node('router', '10.44.0.3');
    $this->reads = new ArrayObject;
});

/** @param list<string> $features */
function roleRemoveExecutor(array $features = ROLE_REMOVE_FEATURES): void
{
    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturn(new Payload(json_encode([
        'actions' => ROLE_REMOVE_ACTIONS, 'node_targets' => ROLE_REMOVE_ACTIONS, 'features' => $features,
    ], JSON_THROW_ON_ERROR)));
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
}

/** @param array<string, mixed> $answers keyed by "action path-or-name"; a missing key answers a failed read */
function roleRemoveReads(array $answers): void
{
    $seen = test()->reads;
    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(static function (int $node, array $orders) use ($answers, $seen): array {
        return array_map(static function (SignedExecutorOrder $order) use ($node, $answers, $seen): array {
            $payload = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
            $input = $payload['input'] ?? [];
            $key = $payload['action'].' '.($input['path'] ?? $input['unit'] ?? $input['name'] ?? '');
            $seen[] = $key;

            return array_key_exists($key, $answers)
                ? ['status' => 'output', 'action' => $payload['action'], 'target' => (string) $node, 'operation' => $order->operation,
                    'stdout' => json_encode($answers[$key], JSON_THROW_ON_ERROR)]
                : ['status' => 'failed', 'action' => $payload['action'], 'target' => (string) $node, 'operation' => $order->operation];
        }, $orders);
    });
}

/** @return array<string, mixed> */
function roleRemoveRow(string $host, array $fields = []): array
{
    return ['ssh' => ['target' => ['host' => $host]], ...$fields];
}

/** @return array<string, mixed> */
function roleRemoveIntent(string $role, array $fields = []): array
{
    return [
        'role' => $role, 'ci_host' => [], 'public_ssh' => [], 'publications' => [], 'native' => [], 'stop_units' => [],
        'remove_units' => [], 'remove_containers' => [], 'files' => [], 'directories' => [], 'certificates' => [],
        'reload_units' => [], 'firewall' => [], ...$fields,
    ];
}

it('withdraws a role in order: publications, units, containers, paths, reload, firewall, then purged data', function (): void {
    roleRemoveExecutor();
    roleRemoveReads([
        'file.read /etc/caddy/Caddyfile' => ['state' => 'present', 'type' => 'file', 'sha256' => str_repeat('c', 64), 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
        'systemd.unit.read orbit-ws.service' => ['load_state' => 'loaded', 'active_state' => 'active'],
        'systemd.unit.read gone.service' => ['load_state' => 'not-found', 'active_state' => 'inactive'],
        'docker.container.read orbit-ws' => ['id' => 'abc123', 'started_at' => '', 'status' => 'running', 'image' => 'ws'],
        'docker.container.read orbit-ws-old' => null,
        'file.read /etc/orbit/ws.env' => ['state' => 'present', 'type' => 'file', 'sha256' => str_repeat('e', 64), 'uid' => 0, 'gid' => 0, 'mode' => '0600'],
        'file.read /srv/orbit/ws' => ['state' => 'present', 'type' => 'directory', 'uid' => 0, 'gid' => 0, 'mode' => '0755'],
        'directory.read /srv/orbit/ws' => ['state' => 'present', 'identity' => ['device' => 1, 'inode' => 2]],
        'file.read /etc/orbit/gone' => ['state' => 'absent'],
    ]);
    $departing = '10.44.0.2';
    $rule = ['action' => 'allow', 'route' => false, 'source' => '10.44.0.0/16', 'destination' => null, 'port' => '6001', 'protocol' => 'tcp', 'comment' => 'orbit-websocket'];
    $intent = roleRemoveIntent('websocket', [
        'publications' => [['node_id' => $this->router->id, 'before' => ['caddy' => ['content' => "old\n"]], 'after' => ['caddy' => ['content' => "new\n"]]]],
        'stop_units' => [roleRemoveRow($departing, ['input' => ['unit' => 'orbit-ws.service']]), roleRemoveRow($departing, ['input' => ['unit' => 'gone.service']])],
        'remove_containers' => [roleRemoveRow($departing, ['input' => ['name' => 'orbit-ws']]), roleRemoveRow($departing, ['input' => ['name' => 'orbit-ws-old']])],
        'files' => [roleRemoveRow($departing, ['path' => '/etc/orbit/ws.env']), roleRemoveRow($departing, ['path' => '/etc/orbit/gone'])],
        'directories' => [roleRemoveRow($departing, ['path' => '/srv/orbit/ws'])],
        'reload_units' => [roleRemoveRow($departing)],
        'firewall' => [roleRemoveRow($departing, ['rule' => $rule])],
        'native' => [roleRemoveRow($departing, ['kind' => 'volume', 'name' => 'orbit-ws-data', 'labels' => ['com.orbit.managed' => 'websocket']])],
    ]);

    $kept = app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: false);
    $purged = app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: true);

    expect(array_keys($kept['steps']))->toBe(['publish-caddy-'.$this->router->id, 'stop-unit-0', 'remove-container-0', 'remove-path-0', 'remove-path-2',
        'reload-units-'.$this->departing->id, 'withdraw-rule-0'])
        ->and($kept['participants'])->toBe([$this->departing->id, $this->router->id])
        ->and($kept['steps']['publish-caddy-'.$this->router->id]['node'])->toBe($this->router->id)
        ->and($kept['steps']['stop-unit-0']['input'])->toMatchArray(['unit' => 'orbit-ws.service', 'enabled' => false, 'state' => 'stopped'])
        ->and($kept['steps']['remove-container-0']['input'])->toMatchArray(['name' => 'orbit-ws', 'state' => 'absent', 'expected_id' => 'abc123'])
        ->and($kept['steps']['remove-path-0']['action'])->toBe('file.ensure')
        ->and($kept['steps']['remove-path-2'])->toMatchArray(['action' => 'directory.discard', 'input' => [
            'path' => '/srv/orbit/ws', 'staging' => '/srv/orbit/ws.orbit-role-remove', 'identity' => ['device' => 1, 'inode' => 2]]])
        ->and($kept['steps']['withdraw-rule-0']['input'])->toBe([...$rule, 'ensure' => 'absent'])
        ->and(array_key_last($purged['steps']))->toBe('purge-volume-0')
        ->and($purged['steps']['purge-volume-0']['input'])->toMatchArray(['name' => 'orbit-ws-data', 'state' => 'absent', 'unlabelled' => true]);
});

it('refuses a CI runner that still runs guests, and drains a missing or idle project', function (array $project, ?string $code): void {
    roleRemoveExecutor();
    roleRemoveReads(['incus.project.read orbit-ci' => $project]);
    $intent = roleRemoveIntent('ci-runner', ['ci_host' => [roleRemoveRow('10.44.0.2', ['input' => []])]]);
    $plan = fn (): array => app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: false);

    if ($code === null) {
        expect(array_keys($plan()['steps']))->toBe(['confirm-node']);

        return;
    }
    expect($plan)->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe($code));
})->with([
    'a guest runs' => [['state' => 'present', 'description' => '', 'config' => [], 'used_by' => ['/1.0/instances/ci-1?project=orbit-ci']], 'node_role.ci_busy'],
    'only profiles use it' => [['state' => 'present', 'description' => '', 'config' => [], 'used_by' => ['/1.0/profiles/default?project=orbit-ci']], null],
    'no project' => [['state' => 'absent'], null],
]);

it('refuses with nothing planned when a Node cannot run an order or answer a read', function (array $features, array $answers): void {
    roleRemoveExecutor($features);
    roleRemoveReads($answers);
    $intent = roleRemoveIntent('database', ['native' => [roleRemoveRow('10.44.0.2', ['kind' => 'resolved_revert', 'link' => 'orbit', 'unless_path' => '/etc/wireguard/orbit.dns-link'])],
        'files' => [roleRemoveRow('10.44.0.2', ['path' => '/etc/orbit/db.env'])]]);

    expect(fn () => app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: false))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('node.executor_unavailable'));
})->with([
    'no revert feature' => [['ufw.ensure_rule_tuple'], ['file.read /etc/orbit/db.env' => ['state' => 'absent']]],
    'a failed read' => [ROLE_REMOVE_FEATURES, []],
]);

it('skips every order for an offline departing Node and still withdraws its publications elsewhere', function (): void {
    roleRemoveExecutor();
    roleRemoveReads(['file.read /etc/caddy/Caddyfile' => ['state' => 'absent']]);
    $intent = roleRemoveIntent('websocket', [
        'publications' => [['node_id' => $this->router->id, 'before' => ['caddy' => ['content' => "old\n"]], 'after' => ['caddy' => ['content' => "new\n"]]]],
        'stop_units' => [roleRemoveRow('10.44.0.2', ['input' => ['unit' => 'orbit-ws.service']])],
        'files' => [roleRemoveRow('10.44.0.2', ['path' => '/etc/orbit/ws.env'])],
        'firewall' => [roleRemoveRow('10.44.0.2', ['rule' => ['comment' => 'orbit-websocket']])],
    ]);

    $plan = app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: false, offline: true);

    expect(array_keys($plan['steps']))->toBe(['publish-caddy-'.$this->router->id])
        ->and($this->reads->getArrayCopy())->toBe(['file.read /etc/caddy/Caddyfile']);
});

it('confirms the Node with one firewall read when the role left nothing on any Node', function (): void {
    roleRemoveExecutor([]);
    roleRemoveReads([]);

    $plan = app(RustNodeRoleRemoval::class)->plan($this->departing, roleRemoveIntent('agent'), purge: false);

    expect($plan)->toBe(['steps' => ['confirm-node' => ['node' => $this->departing->id, 'action' => 'ufw.rule.list',
        'input' => ['comment_prefix' => 'orbit-role-remove']]], 'participants' => [$this->departing->id]]);
});

it('publishes from what the Node holds, so a retry still withdraws a site the record already left out', function (string $live, bool $publishes): void {
    roleRemoveExecutor();
    $file = static fn (string $content): array => ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content), 'uid' => 0, 'gid' => 0, 'mode' => '0644'];
    roleRemoveReads([
        'file.read /etc/caddy/Caddyfile' => $file($live),
        'file.read '.RouteHostSteps::Records => $file($live === "after\n" ? "records\n" : "old records\n"),
        'file.read '.RouteHostSteps::Catalog => $file("catalog\n"),
    ]);
    // A failed first removal: the record already leaves the role out, so the prior publication equals the new one.
    $same = ['caddy' => ['content' => "after\n"], 'dns' => ['records' => "records\n", 'catalog' => "catalog\n"]];
    $intent = roleRemoveIntent('websocket', ['publications' => [['node_id' => $this->router->id, 'before' => $same, 'after' => $same]]]);

    $plan = app(RustNodeRoleRemoval::class)->plan($this->departing, $intent, purge: false);

    expect(array_keys($plan['steps']))->toBe($publishes
        ? ['publish-caddy-'.$this->router->id, 'publish-dns-'.$this->router->id]
        : ['confirm-node']);
    if ($publishes) {
        expect($plan['steps']['publish-caddy-'.$this->router->id]['input']['files'][0]['from_sha256'])->toBe(hash('sha256', "before, with the site\n"));
    }
})->with([
    'the Node still serves the role' => ["before, with the site\n", true],
    'the Node already holds the new files' => ["after\n", false],
]);
