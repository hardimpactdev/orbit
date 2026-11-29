<?php

declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Fleet\ReleaseNodeInputs;
use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Nodes\NodeDesiredConvergeInput;
use App\Domain\Nodes\NodeRoleCertificateInput;
use App\Domain\Nodes\NodeRoleRuntimeInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\SwampRoleUnits;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectType;
use App\Domain\Tasks\TaskGroupStatus;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;
use Illuminate\Support\Facades\Queue;
use Tests\Support\InstancePool;

uses(LazilyRefreshDatabase::class);

/** The agent pin the Gateway delivers: one manifest file per test, so a test can move the pin. */
function digestManifest(string $sha256): string
{
    $path = tempnam(sys_get_temp_dir(), 'agent-manifest-');
    file_put_contents($path, json_encode(['commit' => str_repeat('a', 40), 'version' => '1.2.3',
        'artifacts' => ['linux-x86_64' => ['sha256' => $sha256, 'url' => 'https://artifacts.example/agent']]], JSON_THROW_ON_ERROR));

    return $path;
}

beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
    Process::preventStrayProcesses();
    // The command builds an intent only: an execution copy or a run would go to Swamp through this socket.
    $this->mock(WebSocketClient::class, fn ($mock) => $mock->shouldNotReceive('connect', 'send', 'receive'));
    $this->mock(LeafCertificateSigner::class, fn ($mock) => $mock->shouldReceive('rootCertificate')->andReturn("-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n"));
    $this->manifest = digestManifest(str_repeat('b', 64));
    app()->instance(AgentDelivery::class, new AgentDelivery($this->manifest, '/unused'));
    $control = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.45.0.1', 'public_ssh_host' => '10.45.0.1', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'gateway-key']));
    $control->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $control->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.45.0.2', 'public_ssh_host' => '10.45.0.2', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'app-dev-key']));
    $this->node->forceFill(['agent_secret_hash' => hash('sha256', 'private-test-agent-secret')])->save();
});

afterEach(function (): void {
    @unlink($this->manifest);
});

/** @return array<string,string> */
function convergeDigests(object $test, string ...$names): array
{
    $test->artisan('orbit:node-converge-digest', ['nodes' => $names, '--base' => true])->assertSuccessful();
    $digests = [];
    foreach ($names as $name) {
        $digests[$name] = app(NodeDesiredConvergeInput::class)->baseDigest(Node::query()->where('name', $name)->sole());
    }

    return $digests;
}

it('prints one digest per named Node and writes nothing: no Operation, no execution copy, no row', function (): void {
    $writes = [];
    DB::listen(function ($query) use (&$writes): void {
        if (preg_match('/^\s*(insert|update|delete|replace)\b/i', $query->sql) === 1) {
            $writes[] = $query->sql;
        }
    });
    $expected = json_encode(['gateway' => app(NodeDesiredConvergeInput::class)->baseDigest(Node::query()->where('name', 'gateway')->sole()),
        'app-dev' => app(NodeDesiredConvergeInput::class)->baseDigest($this->node)], JSON_THROW_ON_ERROR);

    $this->artisan('orbit:node-converge-digest', ['nodes' => ['gateway', 'app-dev'], '--base' => true])
        ->expectsOutput($expected)->assertSuccessful();

    expect(json_decode($expected, true))->each->toMatch('/^[0-9a-f]{64}$/')
        ->and($writes)->toBe([])->and(Operation::query()->count())->toBe(0)
        ->and($expected)->not->toContain(hash('sha256', 'private-test-agent-secret'));
    Http::assertNothingSent();
    Process::assertNothingRan();
});

it('gives the same digest twice, seconds apart, and the intent is the base intent of a converge', function (): void {
    // A Node with roles still has a base intent without roles, Tools, a network or a container: the refresh's cuts stay unreached.
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->node->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
    $first = convergeDigests($this, 'app-dev');
    $this->travel(47)->seconds();
    $intent = app(NodeDesiredConvergeInput::class)->baseIntent($this->node);

    expect(convergeDigests($this, 'app-dev'))->toBe($first)
        ->and($intent['roles'])->toBe([])->and($intent['selected_roles'])->toBe([])
        ->and($intent['tools'])->toBe([])->and($intent['network'])->toBeNull()
        // No `container`: the refresh's converge digest leaves out the clone part of the ansible-input behavior, which only a
        // `container.clone` intent runs (swamp/ansible/fleet-converge-inputs.json, `cut_imports`).
        ->and($intent)->not->toHaveKey('container')
        ->and($intent['agent'])->toMatchArray(['sha256' => str_repeat('b', 64), 'url' => 'https://artifacts.example/agent']);
});

it('moves when an input of the base converge moves: the agent pin or the Node user', function (): void {
    $before = convergeDigests($this, 'app-dev')['app-dev'];
    $moved = digestManifest(str_repeat('c', 64));
    app()->instance(AgentDelivery::class, new AgentDelivery($moved, '/unused'));
    $pin = convergeDigests($this, 'app-dev')['app-dev'];
    Node::withoutEvents(fn () => $this->node->forceFill(['user' => 'deploy'])->save());
    $user = convergeDigests($this, 'app-dev')['app-dev'];
    @unlink($moved);

    expect($pin)->not->toBe($before)->and($user)->not->toBe($pin);
});

it('fails for an unknown Node, with no digest printed', function (): void {
    $this->artisan('orbit:node-converge-digest', ['nodes' => ['app-dev', 'missing'], '--base' => true])
        ->expectsOutputToContain('The Node missing is unknown.')->doesntExpectOutputToContain('app-dev":')->assertFailed();
});

it('prints the phase input digest of the default converge without --base, writes nothing and moves with a role', function (): void {
    // docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change: the refresh compares what a default converge would send.
    config(['swamp.run_token' => 'test-token', 'swamp.address' => 'swamp.test', 'swamp.ca_path' => '/test/ca.pem']);
    $read = function (): string {
        $this->artisan('orbit:node-converge-digest', ['nodes' => ['app-dev']])->assertSuccessful();

        return app(NodeDesiredConvergeInput::class)->defaultDigest($this->node);
    };
    $base = app(NodeDesiredConvergeInput::class)->baseDigest($this->node);
    $before = $read();
    $writes = [];
    DB::listen(function ($query) use (&$writes): void {
        if (preg_match('/^\s*(insert|update|delete|replace)\b/i', $query->sql) === 1) {
            $writes[] = $query->sql;
        }
    });
    $again = $read();
    $quiet = $writes;
    $this->node->roles()->create(['role' => RoleName::Database, 'status' => 'active']);
    $moved = app(NodeDesiredConvergeInput::class)->defaultDigest($this->node);

    expect($before)->toMatch('/^[0-9a-f]{64}$/')->and($again)->toBe($before)->and($quiet)->toBe([])
        ->and(Operation::query()->count())->toBe(0)->and($moved)->not->toBe($before)
        ->and(app(NodeDesiredConvergeInput::class)->baseDigest($this->node))->toBe($base);
});

it('carries the units of the Node roles in the base intent, never the serve unit, so the digest moves when their text does', function (): void {
    $gateway = Node::query()->where('name', 'gateway')->sole();
    // The admission of the role records its runtime material; the default capture reads it.
    app(NodeRoleRuntimeInput::class)->prepare($gateway, $gateway->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']));
    $units = app(NodeDesiredConvergeInput::class)->baseIntent($gateway)['role_units'];

    expect(array_column($units, 'name'))->toBe(['orbit-swamp-worker@.service', 'orbit-websocket.service'])
        ->and($units[0]['content'])->toBe(SwampRoleUnits::for('orbit', $gateway->id)['worker'])
        ->and($units[1]['content'])->toContain('Description=Orbit websocket role: Reverb realtime server')
        ->and(array_column($units, 'name'))->not->toContain('orbit-swamp-serve.service')
        // A Node without these roles carries none.
        ->and(app(NodeDesiredConvergeInput::class)->baseIntent($this->node)['role_units'])->toBe([]);

    $before = app(NodeDesiredConvergeInput::class)->baseDigest($gateway);
    expect(app(NodeDesiredConvergeInput::class)->baseDigest($gateway))->toBe($before);
    config(['orbit.websocket.port' => (int) config('orbit.websocket.port') + 1]);
    expect(app(NodeDesiredConvergeInput::class)->baseDigest($gateway))->not->toBe($before);
});

it('also prints the named Node\'s Instance host intent digest as host, empty while the Node has none, and refuses an unknown Node', function (): void {
    // docs/reference/development-containers.md#instance-host-in-the-fleet: the nested-fleet refresh reads it with the base digests.
    $base = app(NodeDesiredConvergeInput::class)->baseDigest($this->node);
    $this->artisan('orbit:node-converge-digest', ['nodes' => ['app-dev'], '--base' => true, '--host' => 'app-dev'])
        ->expectsOutput(json_encode(['app-dev' => $base, 'host' => ''], JSON_THROW_ON_ERROR))->assertSuccessful();
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    InstancePool::give($this->node);
    app(InstanceHostIntent::class)->prepare($this->node);
    $host = app(InstanceHostIntent::class)->digest($this->node->refresh());
    expect($host)->toMatch('/^[0-9a-f]{64}$/');
    $this->artisan('orbit:node-converge-digest', ['nodes' => ['app-dev'], '--base' => true, '--host' => 'app-dev'])
        ->expectsOutput(json_encode(['app-dev' => app(NodeDesiredConvergeInput::class)->baseDigest($this->node), 'host' => $host], JSON_THROW_ON_ERROR))->assertSuccessful();
    $this->artisan('orbit:node-converge-digest', ['nodes' => ['app-dev'], '--base' => true, '--host' => 'nowhere'])
        ->expectsOutputToContain('The Node nowhere is unknown.')->assertFailed();
});

it('gives a role with a certificate leaf the same default digest at each read, though each capture mints a new leaf version', function (): void {
    // docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change: the leaf version is a value of the Operation, not an input.
    config(['swamp.run_token' => 'test-token', 'swamp.address' => 'swamp.test', 'swamp.ca_path' => '/test/ca.pem']);
    $gateway = Node::query()->where('name', 'gateway')->sole();
    // The admission of the role records its runtime material; the default capture reads it.
    app(NodeRoleRuntimeInput::class)->prepare($gateway, $gateway->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']));
    $leaves = fn (): array => app(NodeRoleCertificateInput::class)->capture($gateway, RoleName::WebSocket)['leaves'];

    expect($leaves()[0]['version'])->not->toBe($leaves()[0]['version'])
        ->and(app(NodeDesiredConvergeInput::class)->defaultDigest($gateway))->toBe(app(NodeDesiredConvergeInput::class)->defaultDigest($gateway));
});

it('reads the default digest of an app-dev Node with no Instance bridge yet as its admission would, and the admission time does not move it', function (): void {
    // docs/reference/development-containers.md#what-a-refresh-skips: a healthy Node always has a readable digest.
    config(['swamp.run_token' => 'test-token', 'swamp.address' => 'swamp.test', 'swamp.ca_path' => '/test/ca.pem']);
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $first = app(NodeDesiredConvergeInput::class)->defaultDigest($this->node);
    $this->travel(47)->seconds();

    expect($first)->toMatch('/^[0-9a-f]{64}$/')
        ->and(app(NodeDesiredConvergeInput::class)->defaultDigest($this->node))->toBe($first)
        // The bridge the read allocates rolls back with the rest of the capture.
        ->and(Node::query()->whereKey($this->node->id)->value('instance_bridge'))->toBeNull();
});

it('gives an app-dev Node whose task copy has a run an ended turn left the same default and release role digests at each read', function (): void {
    // docs/reference/development-containers.md#idle-task-copies: the abandoned runs hold no time, so nothing moves while nothing changes.
    config(['swamp.run_token' => 'test-token', 'swamp.address' => 'swamp.test', 'swamp.ca_path' => '/test/ca.pem']);
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    InstancePool::give($this->node);
    $this->node->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
    $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Copy', 'brief' => 'Brief', 'status' => TaskGroupStatus::WaitingForReview]);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->node->id, 'name' => 'copy', 'checkout_path' => '/srv/copy', 'status' => 'active',
        'task_workspace_owner_id' => $group->id]);
    InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $this->node->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.9', 'runtime_version' => 'r', 'agent_version' => 'a',
        't3_port' => 3801, 'container_server' => ContainerServer::Conn, 'power_state' => InstanceRuntimePowerState::Running]);
    $group->update(['taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id]);
    Operation::query()->create(['kind' => OperationKinds::TasksCopyTurn, 'target_type' => OperationKinds::TaskGroupTarget, 'target_id' => $group->id,
        'node_id' => $this->node->id, 'status' => OperationStatus::Cancelled, 'sequence' => 1, 'attempts' => 1, 'state' => ['swamp_run_id' => 'swamp-1'],
        'result' => ['run_id' => 'run-1'],
        'finished_at' => now(), 'input' => ['subtask' => 1, 'thread_id' => 1, 'candidate' => null, 'turn' => ['title' => 'Orbit task 1 thread 1',
            'prompt' => 'Prompt', 't3_thread_id' => 'thread-1', 'admission' => 'confirmed', 'message_id' => 'message-1']]]);
    $default = app(NodeDesiredConvergeInput::class)->defaultDigest($this->node);
    $release = app(ReleaseNodeInputs::class)->roles($this->node->refresh());
    $this->travel(47)->seconds();

    expect(app(NodeDesiredConvergeInput::class)->defaultDigest($this->node))->toBe($default)
        ->and(app(ReleaseNodeInputs::class)->roles($this->node->refresh()))->toBe($release)
        ->and(app(InstanceHostIntent::class)->for($this->node->refresh())['t3_files'][0]['abandoned'] ?? null)->toHaveCount(1);
});

it('names the error of a Node whose intent cannot be built and still prints the digests of the others', function (): void {
    // docs/reference/development-containers.md#what-a-refresh-skips: the refresh reports that Node alone as digest_unreadable.
    // The agent pin has no artifact for this architecture, so the intent of app-dev cannot be built.
    Node::withoutEvents(fn () => $this->node->forceFill(['architecture' => 'aarch64'])->save());
    $gateway = app(NodeDesiredConvergeInput::class)->baseDigest(Node::query()->where('name', 'gateway')->sole());
    $code = Artisan::call('orbit:node-converge-digest', ['nodes' => ['gateway', 'app-dev'], '--base' => true]);
    $read = json_decode(trim(Artisan::output()), true, flags: JSON_THROW_ON_ERROR);

    expect($code)->toBe(0)->and($read['gateway'])->toBe($gateway)->and($read['app-dev'])->toHaveKey('error')
        ->and($read['app-dev']['error'])->toBeString()->not->toBe('');
});
