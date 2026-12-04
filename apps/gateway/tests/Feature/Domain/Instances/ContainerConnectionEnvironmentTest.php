<?php

declare(strict_types=1);

use App\Actions\Instances\StartInstanceEnvironmentSyncAction;
use App\Actions\Instances\UpdateInstanceEnvironmentAction;
use App\Actions\WebSocket\DetachWebSocketAppAction;
use App\Domain\Instances\Environment\ContainerConnectionEnvironment;
use App\Domain\Instances\Environment\EnvironmentFingerprints;
use App\Domain\Instances\Environment\InstanceEnvironmentRenderer;
use App\Domain\Instances\Environment\InstanceEnvironmentStore;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WebSocket\WebSocketAppEnvProjection;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Models\WebSocketApp;
use App\Models\WebSocketAppTarget;
use Dotenv\Exception\InvalidFileException;
use Dotenv\Parser\Parser;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Symfony\Component\Process\Process;

uses(LazilyRefreshDatabase::class);
require_once __DIR__.'/ContainerInstanceHelpers.php';

const CONNECTION_ENV_SECRET = 'connection-env-password-sentinel';

beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
});

/** A running container default with one database recorded by `database:create --instance`, as Instance 24 has. */
function connectionEnvFixture(bool $attach = true): Instance
{
    $node = containerDefaultNode();
    $project = containerDefaultProject();
    $instance = Instance::query()->create(['node_id' => $node->id, 'project_id' => $project->id, 'name' => 'default',
        'checkout_path' => '/workspace/default', 'root' => '.', 'status' => 'active', 'first_setup_pending' => false, 'source_is_laravel' => false]);
    app(InstanceContainer::class)->reserve($instance, $node)->update(['power_state' => 'running', 'seed_commit' => str_repeat('a', 40)]);
    if ($attach) {
        $server = DatabaseServer::query()->create(['slug' => 'beast-mysql', 'driver' => 'mysql', 'node_id' => $node->id, 'tag' => '8.4',
            'port' => 3306, 'root_password' => 'root-sentinel', 'status' => 'active']);
        $connection = DatabaseConnection::query()->forceCreate(['slug' => 'servauto', 'driver' => 'mysql', 'node_id' => $node->id,
            'database_server_id' => $server->id, 'owner_instance_id' => $instance->id, 'host' => $node->wireguard_ip, 'port' => 3306,
            'database' => 'servauto', 'test_database' => 'servauto_test', 'username' => 'servauto_app_default', 'password' => CONNECTION_ENV_SECRET]);
        DatabaseConnectionTarget::query()->create(['instance_id' => $instance->id, 'database_connection_id' => $connection->id,
            'prefix' => 'DB', 'network' => 'wireguard']);
    }

    return $instance->refresh();
}

/** A Swamp vault behind the WebSocket that keeps each put. */
function connectionEnvVault(): object
{
    $socket = new class implements WebSocketClient
    {
        /** @var list<array{key: string, value: string}> */
        public array $puts = [];

        /** @var list<array<string, mixed>> */
        private array $frames = [];

        private bool $open = false;

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
        {
            $this->open = true;
        }

        public function send(array $message): void
        {
            $this->frames[] = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            $frame = end($this->frames);
            $this->puts[] = ['key' => $frame['payload']['key'], 'value' => (string) ($frame['payload']['value'] ?? '')];

            return [['id' => $frame['id'], 'type' => 'vault.put', 'payload' => ['data' => [
                'vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
        }

        public function close(): void
        {
            $this->open = false;
        }

        public function isConnected(): bool
        {
            return $this->open;
        }
    };
    app()->instance(WebSocketClient::class, $socket);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.run_token' => 'run-token']);

    return $socket;
}

it('starts the container Operation from env:sync with key names, the attached paths and the running units only', function (): void {
    $instance = connectionEnvFixture();
    $running = $instance->processes()->create(['name' => 'queue', 'runtime' => 'systemd', 'runtime_config' => ['command' => ['node', 'worker.js']],
        'status' => 'active', 'desired_state' => 'running', 'working_directory' => '/srv/workspace']);
    $stopped = $instance->processes()->create(['name' => 'idle', 'runtime' => 'systemd', 'runtime_config' => ['command' => ['node', 'idle.js']],
        'status' => 'active', 'desired_state' => 'stopped', 'working_directory' => '/srv/workspace']);
    $instance->node->accessibleNodes()->syncWithoutDetaching([$instance->node_id]);

    $this->withServerVariables(['REMOTE_ADDR' => $instance->node->wireguard_ip])
        ->postJson('/api/v1/instances/'.$instance->id.'/environment/sync', ['force' => false])
        ->assertAccepted()->assertJsonPath('data.kind', ContainerConnectionEnvironment::Kind);

    $operation = Operation::query()->where('kind', ContainerConnectionEnvironment::Kind)->sole();
    $plan = $operation->input['connection_environment'];
    $full = app(InstanceContainer::class)->intent($instance, $instance->runtime()->sole());
    expect(Operation::query()->where('kind', 'instance.sync_environment')->exists())->toBeFalse()
        ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $instance->id))
        ->and($plan['keys'])->toBe(['DB_CONNECTION', 'DB_DATABASE', 'DB_HOST', 'DB_PASSWORD', 'DB_PORT', 'DB_USERNAME'])
        ->and($plan['egress'])->toBe([['action' => 'allow', 'destination' => '10.44.0.7/32', 'protocol' => 'tcp', 'destination_port' => '3306', 'state' => 'enabled']])
        ->and(array_intersect(array_map('json_encode', $full['acl_rules']['egress']), array_map('json_encode', $plan['egress'])))->toHaveCount(1)
        ->and($plan['firewall'])->toBe([$full['firewall'][0]])
        ->and($plan['bridge_endpoints'])->toBe([['host' => '10.44.0.7', 'port' => 3306, 'docker' => false]])
        ->and($plan['refresh']['units'])->toContain(app(SystemdProcessRenderer::class)->unitName($running))
        ->and($plan['refresh']['units'])->not->toContain(app(SystemdProcessRenderer::class)->unitName($stopped))
        ->and($operation->input['container']['environment_file'])->toBe('/srv/workspace/.env')
        ->and(json_encode($operation->input))->not->toContain(CONNECTION_ENV_SECRET)->not->toContain('servauto_app_default');
});

it('hands the rendered lines to the run only through one vault copy', function (): void {
    $instance = connectionEnvFixture();
    $vault = connectionEnvVault();
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    $control = containerDefaultNode('control', '10.44.0.209', false);
    $control->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);

    $input = app(ContainerConnectionEnvironment::class)->input($operation);
    $put = collect($vault->puts)->sole();
    $lines = json_decode($put['value'], true, 512, JSON_THROW_ON_ERROR)['lines'];
    expect($put['key'])->toBe('instance-environment-'.$operation->id)
        ->and($lines)->toBe(['DB_CONNECTION' => 'DB_CONNECTION="mysql"', 'DB_DATABASE' => 'DB_DATABASE="servauto"', 'DB_HOST' => 'DB_HOST="10.44.0.7"',
            'DB_PASSWORD' => 'DB_PASSWORD="'.CONNECTION_ENV_SECRET.'"', 'DB_PORT' => 'DB_PORT="3306"', 'DB_USERNAME' => 'DB_USERNAME="servauto_app_default"'])
        ->and($input['execution_secrets'])->toBe(['connection_environment' => ['vault' => 'orbit-control-inputs', 'key' => 'instance-environment-'.$operation->id]])
        ->and(json_encode($input['intent']))->not->toContain(CONNECTION_ENV_SECRET)
        ->and(app(DirectOperation::class)->definition(ContainerConnectionEnvironment::Kind)['workflow'])->toBe('operation-instance-connection-environment');
});

it('refuses a changed set of connections at the run start instead of writing other keys', function (): void {
    $instance = connectionEnvFixture();
    connectionEnvVault();
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    $redis = DatabaseConnection::query()->forceCreate(['slug' => 'cache', 'driver' => 'redis', 'node_id' => $instance->node_id,
        'host' => '10.44.0.7', 'port' => 6379, 'database' => '1']);
    DatabaseConnectionTarget::query()->create(['instance_id' => $instance->id, 'database_connection_id' => $redis->id, 'prefix' => 'REDIS', 'network' => 'wireguard']);

    expect(fn () => app(ContainerConnectionEnvironment::class)->input($operation))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('env.connection_changed'));
});

it('refuses a stopped container and busy lifecycle work before any Operation', function (string $case, string $code): void {
    $instance = connectionEnvFixture();
    match ($case) {
        'stopped' => $instance->runtime()->update(['power_state' => 'stopped']),
        'lifecycle' => $instance->update(['status' => 'checkout_prepared']),
        default => null,
    };
    expect(fn () => app(StartInstanceEnvironmentSyncAction::class)->execute($instance))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->toBe($code));
    expect(Operation::query()->count())->toBe(0);
})->with([['stopped', 'process.target_inactive'], ['lifecycle', 'instance.lifecycle_busy']]);

it('writes an attached private websocket app\'s keys and reconciles its exact path, and a run with no key withdraws a removed app\'s path', function (): void {
    $instance = connectionEnvFixture(false);
    $services = containerDefaultNode('Services', '10.44.0.3', false);
    $services->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']);
    $app = WebSocketApp::query()->create(['name' => 'tool', 'app_id' => '1001', 'key' => 'reverb-key', 'secret' => CONNECTION_ENV_SECRET, 'credential_generation' => 1]);
    $target = WebSocketAppTarget::query()->create(['websocket_app_id' => $app->id, 'instance_id' => $instance->id]);
    // The attach stores the projected keys; env:sync reads them from the store.
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, app(WebSocketAppEnvProjection::class)->project($app, $target));
    $vault = connectionEnvVault();

    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);

    $plan = $operation->input['connection_environment'];
    expect($plan['keys'])->toBe(['BROADCAST_CONNECTION', 'REVERB_APP_ID', 'REVERB_APP_KEY', 'REVERB_APP_SECRET', 'REVERB_HOST', 'REVERB_PORT', 'REVERB_SCHEME'])
        ->and($plan['websocket'])->toBe([
            'egress' => ['action' => 'allow', 'destination' => '10.44.0.3/32', 'protocol' => 'tcp', 'destination_port' => '8443', 'state' => 'enabled',
                'description' => 'Orbit websocket app'],
            'bridge_endpoint' => ['host' => '10.44.0.3', 'port' => 8443, 'docker' => false],
            'firewall' => ['rule' => 'allow', 'interface_in' => 'orbitinst0', 'from_ip' => '10.253.0.2', 'to_ip' => '10.44.0.3', 'to_port' => '8443',
                'proto' => 'tcp', 'comment' => "orbit:instance-{$instance->id}-websocket", 'route' => 'yes', 'interface_out' => 'orbit']])
        ->and($plan['websocket_comment'])->toBe("orbit:instance-{$instance->id}-websocket")
        ->and($plan['private_names'])->toBe([['name' => 'reverb.orbit', 'host' => '10.44.0.3', 'port' => 8443]])
        ->and(explode(',', $plan['proxy_environment']['NO_PROXY']))->toContain('reverb.orbit')
        // Database paths stay add-only and separate.
        ->and($plan['egress'])->toBe([])->and($plan['firewall'])->toBe([])
        ->and(json_encode($operation->input))->not->toContain(CONNECTION_ENV_SECRET);
    containerDefaultNode('control', '10.44.0.209', false)->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    app(ContainerConnectionEnvironment::class)->input($operation);
    $lines = json_decode(collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'], true, 512, JSON_THROW_ON_ERROR)['lines'];
    expect($lines['REVERB_HOST'])->toBe('REVERB_HOST="reverb.orbit"')->and($lines['REVERB_PORT'])->toBe('REVERB_PORT="8443"');

    // The app is removed: the next sync has no key to write, still runs, and its plan has no websocket path, so the run withdraws it.
    $operation->forceFill(['status' => 'succeeded', 'lock_key' => null])->save();
    $target->delete();
    $removed = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
    expect($removed->input['connection_environment']['keys'])->toBe([])
        ->and($removed->input['connection_environment']['websocket'])->toBeNull()
        ->and($removed->input['connection_environment']['private_names'])->toBe([])
        ->and($removed->input['connection_environment']['proxy_environment'])->toBeNull()
        ->and($removed->input['connection_environment']['websocket_comment'])->toBe("orbit:instance-{$instance->id}-websocket");
});

it('keeps the host Instance on the full render path', function (): void {
    $instance = connectionEnvFixture();
    $instance->runtime()->delete();
    expect(fn () => app(StartInstanceEnvironmentSyncAction::class)->execute($instance->refresh()))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->not->toBe('env.connection_missing'));
    expect(Operation::query()->where('kind', ContainerConnectionEnvironment::Kind)->exists())->toBeFalse();
});

it('projects the key names of the result and records the written keys as Orbit-owned', function (): void {
    $instance = connectionEnvFixture();
    // An owned key that is still stored stays Orbit's; only a key no longer stored is removed.
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_KEY' => 'base64:fixture']);
    connectionEnvCreated($instance, ['APP_KEY']);
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    expect($operation->input['connection_environment']['remove'])->toBe([]);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'connection-env-proof']])->save();
    $result = ['environment' => ['status' => 'changed', 'written' => ['DB_HOST', 'DB_PORT'], 'added' => ['DB_PASSWORD'], 'kept' => ['DB_USERNAME'], 'unchanged' => ['DB_CONNECTION']],
        'network' => ['egress_added' => 1, 'firewall' => 1], 'restarted' => ['orbit-process-1.service']];

    $projected = app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'succeeded', 'run_id' => 'connection-env-proof',
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(), 'result' => $result]);

    expect($projected->result)->toBe($result)
        ->and($instance->refresh()->environment_owned_keys)->toBe(['APP_KEY', 'DB_CONNECTION', 'DB_HOST', 'DB_PASSWORD', 'DB_PORT']);
});

it('records nothing as owned after a failed write', function (): void {
    $instance = connectionEnvFixture();
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'connection-env-fail']])->save();

    $projected = app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'failed', 'run_id' => 'connection-env-fail',
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['error_code' => 'env.configuration_invalid', 'error_detail' => 'line 4']]);

    expect($projected->error_code)->toBe('env.configuration_invalid')
        ->and($instance->refresh()->environment_owned_keys)->toBeNull();
});

/** The connection fixture with its Route, so env:update and placeholders resolve. */
function pendingKeysFixture(): Instance
{
    $instance = connectionEnvFixture();
    $instance->forceFill(['provisioning_step' => 'active'])->save();
    $route = Route::query()->create(['kind' => 'app', 'project_id' => $instance->project_id, 'node_id' => $instance->node_id, 'provenance' => 'explicit',
        'publication' => 'private', 'domain' => 'default.tool.test', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $route->update(['status' => 'active']);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool', 'VITE_REVERB_HOST' => 'old.example']);

    return $instance->refresh();
}

/** Run one sync to its end: admission, the vault copy of the lines, and the projection of the given outcome. */
function pendingKeysSync(Instance $instance, string $status = 'succeeded'): array
{
    $vault = connectionEnvVault();
    if (! Node::query()->where('name', 'control')->exists()) {
        containerDefaultNode('control', '10.44.0.209', false)->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    }
    $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
    app(ContainerConnectionEnvironment::class)->input($operation);
    $lines = json_decode(collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'], true, 512, JSON_THROW_ON_ERROR)['lines'];
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'pending-'.$operation->id]])->save();
    $keys = $operation->input['connection_environment']['keys'];
    app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => $status, 'run_id' => 'pending-'.$operation->id,
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => $status === 'succeeded' ? ['environment' => ['status' => 'changed', 'written' => $keys, 'added' => [], 'kept' => [], 'unchanged' => []]]
            : ['error_code' => 'env.configuration_invalid']]);
    $operation->forceFill(['lock_key' => null])->save();

    return ['keys' => $keys, 'lines' => $lines];
}

it('marks a key env:update stores on a container Instance for the next sync, also when the stored value was the same', function (): void {
    $instance = pendingKeysFixture();

    $same = app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'VITE_REVERB_HOST', 'old.example');
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'APP_NAME', 'Tool 2');

    expect($same->changed)->toBeFalse()
        ->and($instance->refresh()->environment_pending_keys)->toBe(['APP_NAME', 'VITE_REVERB_HOST']);
});

it('marks nothing on a host Instance, whose sync renders the whole file', function (): void {
    $instance = pendingKeysFixture();
    $instance->runtime()->delete();

    app(UpdateInstanceEnvironmentAction::class)->execute($instance->refresh(), 'APP_NAME', 'Tool 2');

    expect($instance->refresh()->environment_pending_keys)->toBeNull();
});

it('writes a pending key once, rendered with its placeholder, lets a connection line win, and leaves a later hand edit alone', function (): void {
    $instance = pendingKeysFixture();
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'VITE_REVERB_HOST', 'reverb.{{instance.domain}}');
    // A pending key of a connection's name keeps the connection's line.
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'DB_HOST', 'hand.example');

    $first = pendingKeysSync($instance);

    expect($first['keys'])->toContain('VITE_REVERB_HOST')->toContain('DB_HOST')
        ->and($first['lines']['VITE_REVERB_HOST'])->toBe('VITE_REVERB_HOST="reverb.default.tool.test"')
        ->and($first['lines']['DB_HOST'])->toBe('DB_HOST="10.44.0.7"')
        ->and($first['lines'])->not->toHaveKey('APP_NAME')
        ->and($instance->refresh()->environment_pending_keys)->toBeNull();

    // Someone edits the line by hand after that sync: the next sync names no such key, so the writer leaves the line as it is.
    $second = pendingKeysSync($instance);
    expect($second['keys'])->toBe(['DB_CONNECTION', 'DB_DATABASE', 'DB_HOST', 'DB_PASSWORD', 'DB_PORT', 'DB_USERNAME']);
});

it('keeps the pending keys after a failed sync and drops a key whose stored value is gone', function (): void {
    $instance = pendingKeysFixture();
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'VITE_REVERB_HOST', 'new.example');
    $instance->refresh()->forceFill(['environment_pending_keys' => ['GONE_KEY', 'VITE_REVERB_HOST']])->save();

    $failed = pendingKeysSync($instance, 'failed');

    expect($failed['keys'])->toContain('VITE_REVERB_HOST')->not->toContain('GONE_KEY')
        ->and($instance->refresh()->environment_pending_keys)->toBe(['GONE_KEY', 'VITE_REVERB_HOST']);

    pendingKeysSync($instance);
    expect($instance->refresh()->environment_pending_keys)->toBeNull();
});

it('refuses env:update on a container while an env:sync runs, so no stored value is lost when that sync clears its keys', function (): void {
    $instance = pendingKeysFixture();
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'VITE_REVERB_HOST', 'first.example');
    app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);

    expect(fn () => app(UpdateInstanceEnvironmentAction::class)->execute($instance->refresh(), 'VITE_REVERB_HOST', 'second.example'))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('instance.lifecycle_busy'));
    expect(app(InstanceEnvironmentStore::class)->values($instance)['VITE_REVERB_HOST'])->toBe('first.example');
});

it('removes a detached websocket app\'s keys at the next sync, so its secret does not stay in the file, and keeps keys Orbit never wrote', function (): void {
    // Instance 4321, 2026-12-04: attach, sync, detach, sync. The second sync reported `unchanged` and all seven keys stayed in `.env`.
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    connectionEnvCreated($instance, ['APP_NAME']);
    $instance->forceFill(['provisioning_step' => 'active'])->save();
    $services = containerDefaultNode('Services', '10.44.0.3', false);
    $services->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']);
    $app = WebSocketApp::query()->create(['name' => 'omega-migration', 'app_id' => '1001', 'key' => 'reverb-key', 'secret' => CONNECTION_ENV_SECRET, 'credential_generation' => 1]);
    $target = WebSocketAppTarget::query()->create(['websocket_app_id' => $app->id, 'instance_id' => $instance->id]);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, app(WebSocketAppEnvProjection::class)->project($app, $target));

    $attached = pendingKeysSync($instance);
    expect($attached['keys'])->toBe(WebSocketAppEnvProjection::Keys)
        ->and($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME', ...WebSocketAppEnvProjection::Keys]);

    app(DetachWebSocketAppAction::class)->execute($instance->refresh(), $app);
    expect(array_keys(app(InstanceEnvironmentStore::class)->values($instance)))->toBe(['APP_NAME']);

    $vault = connectionEnvVault();
    $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
    expect($operation->input['connection_environment']['keys'])->toBe([])
        ->and($operation->input['connection_environment']['remove'])->toBe(WebSocketAppEnvProjection::Keys)
        ->and(json_encode($operation->input))->not->toContain(CONNECTION_ENV_SECRET);
    app(ContainerConnectionEnvironment::class)->input($operation);
    $raw = collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'];
    $copy = json_decode($raw, true, 512, JSON_THROW_ON_ERROR);
    $written = $instance->refresh()->environment_written_fingerprints;
    // The copy names each key with the fingerprint of the value the first sync wrote; the Operation input holds names only.
    expect(array_keys($written))->toBe(['APP_NAME', ...WebSocketAppEnvProjection::Keys])
        ->and($copy['lines'])->toBe([])
        ->and($copy['remove'])->toBe(array_intersect_key($written, array_flip(WebSocketAppEnvProjection::Keys)))
        ->and($copy['fingerprint_key'])->toBe(app(EnvironmentFingerprints::class)->key($instance->id))
        ->and(json_encode($operation->input))->not->toContain($copy['fingerprint_key'])
        ->and(json_encode($operation->input))->not->toContain($written['REVERB_APP_SECRET']);

    // The file holds the lines the first sync wrote, untouched since, beside a line of the owner's: Orbit's go, the owner's stays.
    $ran = connectionEnvWriter($raw, "APP_NAME=Tool\nCUSTOM=mine\n".implode("\n", $attached['lines'])."\n");
    expect($ran['result']['removed'])->toBe(WebSocketAppEnvProjection::Keys)
        ->and($ran['file'])->toBe("APP_NAME=Tool\nCUSTOM=mine\n");

    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'detach-'.$operation->id]])->save();
    app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'succeeded', 'run_id' => 'detach-'.$operation->id,
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(), 'result' => ['environment' => $ran['result']]]);
    $operation->forceFill(['lock_key' => null])->save();

    // The keys are Orbit's no more: the sync after that has nothing to remove, and a stored key Orbit wrote stays.
    expect($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME'])
        ->and(array_keys($instance->environment_written_fingerprints))->toBe(['APP_NAME'])
        ->and(app(ContainerConnectionEnvironment::class)->withdrawn($instance, []))->toBe([]);
});

it('refuses a changed set of keys to remove at the run start', function (): void {
    $instance = connectionEnvFixture();
    connectionEnvCreated($instance, ['REVERB_APP_SECRET']);
    connectionEnvVault();
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    expect($operation->input['connection_environment']['remove'])->toBe(['REVERB_APP_SECRET']);
    // The key is stored again before the run starts: removing its line would drop a key Orbit now holds.
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['REVERB_APP_SECRET' => 'again']);

    expect(fn () => app(ContainerConnectionEnvironment::class)->input($operation))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('env.connection_changed'));
});

/**
 * Run the Node writer (swamp/ansible/instance_env_keys.py) on a `.env` with the vault copy PHP produced, through a stand-in `incus` that
 * runs the command on a local folder.
 *
 * @return array{result: array<string, mixed>, file: string}
 */
function connectionEnvWriter(string $copy, string $file): array
{
    $folder = sys_get_temp_dir().'/orbit-env-writer-'.bin2hex(random_bytes(6));
    mkdir($folder.'/bin', 0700, true);
    file_put_contents($folder.'/.env', $file);
    file_put_contents($folder.'/bin/incus', <<<'PY'
#!/usr/bin/python3
import os, subprocess, sys
root, args = os.environ['WRITER_FIXTURE'], sys.argv[1:]
if args[2:4] == ['file', 'delete']:
    try:
        os.unlink(root + '/.env.orbit-keys')
    except FileNotFoundError:
        sys.stderr.write('Error: file does not exist\n')
        sys.exit(1)
    sys.exit(0)
sys.exit(subprocess.run([a.replace('/srv/workspace', root) for a in args[args.index('--') + 1:]]).returncode)
PY);
    chmod($folder.'/bin/incus', 0700);
    try {
        $run = new Process(['timeout', '20', 'python3', '-c', (string) file_get_contents(base_path('../../swamp/ansible/instance_env_keys.py')),
            'fixture', 'instance-1', '/srv/workspace/.env'], env: ['PATH' => $folder.'/bin:/usr/bin:/bin', 'WRITER_FIXTURE' => $folder]);
        $run->setInput($copy);
        $run->run();

        return ['result' => json_decode($run->getOutput(), true, 16, JSON_THROW_ON_ERROR), 'file' => (string) file_get_contents($folder.'/.env')];
    } finally {
        exec('rm -rf '.escapeshellarg($folder));
    }
}

it('hands a removal-only copy the Node writer accepts: `lines` is an object, and the deleted app\'s secret leaves the file', function (): void {
    $fingerprints = app(EnvironmentFingerprints::class);
    $copy = ContainerConnectionEnvironment::copy([], ['REVERB_APP_SECRET' => $fingerprints->of(7, 'REVERB_APP_SECRET', CONNECTION_ENV_SECRET),
        'REVERB_HOST' => $fingerprints->of(7, 'REVERB_HOST', 'reverb.orbit')], $fingerprints->key(7));
    expect($copy)->toStartWith('{"lines":{},');

    $ran = connectionEnvWriter($copy, "APP_NAME=Omega\nREVERB_APP_SECRET=\"".CONNECTION_ENV_SECRET."\"\nREVERB_HOST=reverb.orbit\nCUSTOM=kept\n");

    expect($ran['result']['status'])->toBe('changed')
        ->and($ran['result']['removed'])->toBe(['REVERB_APP_SECRET', 'REVERB_HOST'])
        ->and($ran['file'])->toBe("APP_NAME=Omega\nCUSTOM=kept\n");
});

it('removes no line on a container after an attach and a detach with no sync between, and keeps the host\'s detach ownership', function (): void {
    // Someone wrote BROADCAST_CONNECTION=log by hand; an attach and a detach with no sync between never wrote it, so it is not Orbit's.
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    $instance->forceFill(['environment_owned_keys' => ['APP_NAME'], 'provisioning_step' => 'active'])->save();
    $app = WebSocketApp::query()->create(['name' => 'tool', 'app_id' => '1001', 'key' => 'reverb-key', 'secret' => CONNECTION_ENV_SECRET, 'credential_generation' => 1]);
    $attach = function () use ($instance, $app): void {
        $target = WebSocketAppTarget::query()->create(['websocket_app_id' => $app->id, 'instance_id' => $instance->id]);
        app(InstanceEnvironmentStore::class)->seedForCreate($instance, app(WebSocketAppEnvProjection::class)->project($app, $target));
    };

    $attach();
    app(DetachWebSocketAppAction::class)->execute($instance->refresh(), $app);

    expect($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME'])
        ->and(app(ContainerConnectionEnvironment::class)->start($instance, null, null)->input['connection_environment']['remove'])->toBe([]);

    // A host sync renders the whole file: there a detach still records the forgotten keys, so its admission does not refuse them.
    Operation::query()->update(['lock_key' => null, 'status' => 'succeeded']);
    $instance->runtime()->delete();
    $attach();
    app(DetachWebSocketAppAction::class)->execute($instance->refresh(), $app);
    expect($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME', ...WebSocketAppEnvProjection::Keys]);
});

it('runs a plan admitted before removal existed as admitted, write-only, and checks a plan that admitted no removal', function (): void {
    $instance = connectionEnvFixture();
    connectionEnvCreated($instance, ['REVERB_APP_SECRET']);
    $vault = connectionEnvVault();
    containerDefaultNode('control', '10.44.0.209', false)->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $operation = app(ContainerConnectionEnvironment::class)->start($instance, null, null);
    $plan = $operation->input['connection_environment'];
    unset($plan['remove']);
    $operation->forceFill(['input' => [...$operation->input, 'connection_environment' => $plan]])->save();

    app(ContainerConnectionEnvironment::class)->input($operation->refresh());
    $copy = json_decode(collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'], true, 512, JSON_THROW_ON_ERROR);
    expect($copy)->not->toHaveKey('remove')->and(array_keys($copy['lines']))->toBe($plan['keys']);

    // A new plan that admitted `remove: []` is checked: the key became removable after admission.
    $operation->forceFill(['input' => [...$operation->input, 'connection_environment' => [...$plan, 'remove' => []]]])->save();
    expect(fn () => app(ContainerConnectionEnvironment::class)->input($operation->refresh()))->toThrow(
        fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('env.connection_changed'));
});

/**
 * A create of the Instance whose render wrote these keys into its file, as DevelopmentInstanceCreateProjection records them: owned,
 * with the fingerprint of each stored value as Orbit wrote it.
 *
 * @param  list<string>  $keys
 */
function connectionEnvCreated(Instance $instance, array $keys): void
{
    $stored = app(InstanceEnvironmentStore::class)->values($instance);
    $instance->forceFill(['environment_owned_keys' => $keys, 'environment_written_fingerprints' => collect($keys)
        ->mapWithKeys(fn (string $key): array => [$key => app(EnvironmentFingerprints::class)->of($instance->id, $key, $stored[$key] ?? '')])->all()])->save();
}

it('keeps a hand-written line that an older detach recorded as owned without a write, and drops it from the owned keys', function (): void {
    // Before this change, a detach recorded every forgotten key as owned: REVERB_HOST, written by hand, then an attach and a detach with
    // no sync between, sits in the owned keys of an upgraded container though Orbit never wrote it.
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    connectionEnvCreated($instance, ['APP_NAME']);
    $instance->forceFill(['environment_owned_keys' => ['APP_NAME', 'REVERB_HOST']])->save();
    $vault = connectionEnvVault();
    containerDefaultNode('control', '10.44.0.209', false)->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);

    $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
    app(ContainerConnectionEnvironment::class)->input($operation);
    $copy = collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'];
    expect($operation->input['connection_environment']['remove'])->toBe([])
        ->and($copy)->toStartWith('{"lines":{},"remove":{},')
        ->and(json_decode($copy, true, 512, JSON_THROW_ON_ERROR)['remove'])->toBe([]);

    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'upgrade-'.$operation->id]])->save();
    app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'succeeded', 'run_id' => 'upgrade-'.$operation->id,
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['environment' => ['status' => 'unchanged', 'written' => [], 'added' => [], 'kept' => [], 'unchanged' => [], 'removed' => []]]]);

    expect($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME']);
});

it('removes nothing an Instance from before fingerprints wrote: no value Orbit wrote then can be proven', function (): void {
    // Instance 4321 before this change: a sync added the seven keys, a detach forgot them and kept them owned. The Operations hold key
    // names only, never a value, so no fingerprint can be recovered: the lines stay, the deleted app's secret too. Deleting a user's
    // line would be worse.
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    Operation::query()->create(['kind' => ContainerConnectionEnvironment::Kind, 'target_type' => 'instance', 'target_id' => $instance->id,
        'node_id' => $instance->node_id, 'status' => 'succeeded', 'input' => ['connection_environment' => ['keys' => WebSocketAppEnvProjection::Keys]],
        'result' => ['environment' => ['status' => 'changed', 'written' => [], 'added' => WebSocketAppEnvProjection::Keys, 'kept' => [], 'unchanged' => []]]]);
    $instance->forceFill(['environment_owned_keys' => ['APP_NAME', ...WebSocketAppEnvProjection::Keys]])->save();
    connectionEnvVault();

    $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);

    expect($instance->environment_written_fingerprints)->toBeNull()
        ->and($operation->input['connection_environment']['remove'])->toBe([])
        ->and(app(ContainerConnectionEnvironment::class)->withdrawn($instance, []))->toBe([]);
});

it('records the values a sync wrote before a later step failed, so a detach removes them, and keeps a key a failed removal did not reach', function (): void {
    // The writer added the websocket app's keys, then `systemctl try-restart` failed: the run failed, and its result kept the writer's receipt.
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    connectionEnvCreated($instance, ['APP_NAME']);
    $instance->forceFill(['provisioning_step' => 'active'])->save();
    containerDefaultNode('Services', '10.44.0.3', false)->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']);
    $app = WebSocketApp::query()->create(['name' => 'tool', 'app_id' => '1001', 'key' => 'reverb-key', 'secret' => CONNECTION_ENV_SECRET, 'credential_generation' => 1]);
    $target = WebSocketAppTarget::query()->create(['websocket_app_id' => $app->id, 'instance_id' => $instance->id]);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, app(WebSocketAppEnvProjection::class)->project($app, $target));
    $vault = connectionEnvVault();
    containerDefaultNode('control', '10.44.0.209', false)->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    // One sync whose restart fails: the writer runs on `$file` with the vault copy, and its receipt is the failed run's.
    $run = function (string $file) use ($instance, $vault): array {
        $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
        app(ContainerConnectionEnvironment::class)->input($operation);
        $ran = connectionEnvWriter(collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'], $file);
        $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'restart-'.$operation->id]])->save();
        $projected = app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'failed', 'run_id' => 'restart-'.$operation->id,
            'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'result' => ['error_code' => 'instance.connection_environment_failed', 'environment' => $ran['result']]]);
        $projected->forceFill(['lock_key' => null])->save();

        return [$projected, $ran];
    };

    [$failed, $written] = $run("APP_NAME=Tool\n");

    expect($failed->status)->toBe(OperationStatus::Failed)
        ->and($written['result']['added'])->toBe(WebSocketAppEnvProjection::Keys)
        ->and(array_keys($instance->refresh()->environment_written_fingerprints))->toBe(['APP_NAME', ...WebSocketAppEnvProjection::Keys])
        ->and($instance->environment_owned_keys)->toBe(['APP_NAME', ...WebSocketAppEnvProjection::Keys]);

    // The detach; that removal's restart fails too. REVERB_SCHEME's line is gone already, so the writer does not reach it: its
    // fingerprint stays for a later sync. The lines Orbit wrote, untouched, go.
    app(DetachWebSocketAppAction::class)->execute($instance->refresh(), $app);
    $file = implode('', array_map(fn (string $line): string => $line."\n", array_filter(explode("\n", $written['file']), fn (string $line): bool => $line !== '' && ! str_starts_with($line, 'REVERB_SCHEME='))));
    [, $removed] = $run($file);

    expect($removed['result']['removed'])->toBe(array_values(array_diff(WebSocketAppEnvProjection::Keys, ['REVERB_SCHEME'])))
        ->and($removed['file'])->toBe("APP_NAME=Tool\n")
        ->and(array_keys($instance->refresh()->environment_written_fingerprints))->toBe(['APP_NAME', 'REVERB_SCHEME'])
        ->and($instance->environment_owned_keys)->toBe(['APP_NAME', 'REVERB_SCHEME']);
});

it('removes only the line Orbit wrote: a value someone replaced, or an assignment someone appended, stays', function (): void {
    $instance = connectionEnvFixture(false);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, ['APP_NAME' => 'Tool']);
    connectionEnvCreated($instance, ['APP_NAME']);
    $instance->forceFill(['provisioning_step' => 'active'])->save();
    containerDefaultNode('Services', '10.44.0.3', false)->roles()->create(['role' => RoleName::WebSocket, 'status' => 'active']);
    $app = WebSocketApp::query()->create(['name' => 'tool', 'app_id' => '1001', 'key' => 'reverb-key', 'secret' => CONNECTION_ENV_SECRET, 'credential_generation' => 1]);
    $target = WebSocketAppTarget::query()->create(['websocket_app_id' => $app->id, 'instance_id' => $instance->id]);
    app(InstanceEnvironmentStore::class)->seedForCreate($instance, app(WebSocketAppEnvProjection::class)->project($app, $target));
    $attached = pendingKeysSync($instance);
    // After that sync someone replaced BROADCAST_CONNECTION by hand and appended a REVERB_APP_SECRET of their own.
    $lines = [...$attached['lines'], 'BROADCAST_CONNECTION' => 'BROADCAST_CONNECTION=log'];
    $file = "APP_NAME=Tool\n".implode("\n", $lines)."\nREVERB_APP_SECRET=mine\n";
    app(DetachWebSocketAppAction::class)->execute($instance->refresh(), $app);
    $vault = connectionEnvVault();

    $operation = app(ContainerConnectionEnvironment::class)->start($instance->refresh(), null, null);
    app(ContainerConnectionEnvironment::class)->input($operation);
    $ran = connectionEnvWriter(collect($vault->puts)->firstWhere('key', 'instance-environment-'.$operation->id)['value'], $file);

    expect($operation->input['connection_environment']['remove'])->toBe(WebSocketAppEnvProjection::Keys)
        ->and($ran['result']['removed'])->toBe(array_values(array_diff(WebSocketAppEnvProjection::Keys, ['BROADCAST_CONNECTION'])))
        ->and($ran['result']['kept'])->toBe(['BROADCAST_CONNECTION', 'REVERB_APP_SECRET'])
        ->and($ran['file'])->toBe("APP_NAME=Tool\nBROADCAST_CONNECTION=log\nREVERB_APP_SECRET=mine\n");

    // The kept lines are their owner's: Orbit no longer owns or fingerprints the key, so no later sync touches them.
    $operation->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'kept-'.$operation->id]])->save();
    app(ContainerConnectionEnvironment::class)->apply($operation, ['status' => 'succeeded', 'run_id' => 'kept-'.$operation->id,
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(), 'result' => ['environment' => $ran['result']]]);
    expect($instance->refresh()->environment_owned_keys)->toBe(['APP_NAME'])
        ->and(array_keys($instance->environment_written_fingerprints))->toBe(['APP_NAME']);
});

it('reads a `${...}` reference in a value as phpdotenv does, not in a comment, single quotes or an escape', function (string $value, bool $reference): void {
    try {
        $parsed = (new Parser)->parse('K='.$value)[0]->getValue()->get();
        $php = collect($parsed->getVars())->contains(fn (int $at): bool => mb_substr($parsed->getChars(), $at + 1, 1) === '{');
    } catch (InvalidFileException) {
        $php = false;
    }
    $python = new Process(['timeout', '20', 'python3', '-I', '-c', 'import importlib.util, sys; spec = importlib.util.spec_from_file_location("writer", sys.argv[1]); '
        .'writer = importlib.util.module_from_spec(spec); spec.loader.exec_module(writer); print(writer.references(sys.stdin.buffer.read()))',
        base_path('../../swamp/ansible/instance_env_keys.py')]);
    $python->setInput('K='.$value);
    $python->mustRun();

    expect($php)->toBe($reference)->and(trim($python->getOutput()))->toBe($reference ? 'True' : 'False');
})->with([
    'secret with a reference in its comment' => ['"dummy" # formerly ${SHARED_SECRET}', false],
    'quoted reference' => ['"${SHARED_SECRET}"', true],
    'quoted reference with spaces and a comment' => ['  "${A}"  # c', true],
    'unquoted reference' => ['${A}', true],
    'single quotes' => ["'\${A}'", false],
    'escaped in double quotes, as Orbit writes' => ['"a\${b}"', false],
    'a backslash before it, unquoted' => ['a\${b}', true],
    'an escaped backslash before it' => ['"\\\\${A}"', true],
    'unquoted comment after a space' => ['dummy #${A}', false],
    'unquoted comment without a space' => ['dummy#${A}', false],
    'unquoted text after a space' => ['x ${A}', false],
    'text after a closing quote' => ['"x" ${A}', false],
    'a dollar without a brace' => ['"pa$$word"', false],
    'a dollar before a reference' => ['"$${A}"', true],
    'a missing closing quote' => ['"open ${A}', false],
    'an unknown escape' => ['"a\q${A}"', false],
    'a multi-line value' => ["\"a\n\${B}\"", true],
]);

it('fingerprints a value as the Node writer does, so a value Orbit wrote matches in any quoting and nothing else does', function (string $value, bool $valid = true): void {
    // The Gateway reads the value with phpdotenv; the writer with its own reading of phpdotenv's states. Both must give the same bytes.
    $fingerprints = app(EnvironmentFingerprints::class);
    $php = $fingerprints->ofContent(5, 'K='.$value)['K'] ?? 'none';
    $python = new Process(['timeout', '20', 'python3', '-I', '-c', 'import importlib.util, sys; spec = importlib.util.spec_from_file_location("writer", sys.argv[1]); '
        .'writer = importlib.util.module_from_spec(spec); spec.loader.exec_module(writer); print(writer.fingerprint(sys.argv[2].encode(), "K", sys.stdin.buffer.read()) or "none")',
        base_path('../../swamp/ansible/instance_env_keys.py'), $fingerprints->key(5)]);
    $python->setInput('K='.$value);
    $python->mustRun();

    // A value phpdotenv refuses has no fingerprint on either side, so it never matches.
    expect(trim($python->getOutput()))->toBe($php)->and($php !== 'none')->toBe($valid);
})->with([
    'unquoted' => ['reverb'],
    'unquoted with a comment' => ['reverb # by Orbit'],
    'double quotes' => ['"reverb"'],
    'Orbit\'s own quoting of a hard secret' => [InstanceEnvironmentRenderer::quote("pw-Secret\$1\"x\\y\n\${z}")],
    'every escape' => ['"q\" b\\\\ d\$ f\f n\n r\r t\t v\v"'],
    'single quotes keep backslashes' => ["'a\\n\\\"b'"],
    'spaces around' => ['   "x y"   '],
    'multibyte' => ['"päss wörd ✓"'],
    'empty' => [''],
    'empty quotes' => ['""'],
    'a reference' => ['"${A}-b"'],
    'an unknown escape' => ['"a\q"', false],
    'a missing closing quote' => ['"open', false],
    'text after a closing quote' => ['"x" y', false],
]);
