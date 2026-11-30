<?php

declare(strict_types=1);

use App\Actions\Nodes\AdmitNodeRoleOperationAction;
use App\Actions\Nodes\RecordAgentClientsAction;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Nodes\RoleName;
use App\Domain\RoutedClients\CodexLaunchArgs;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\RoutedClientInstance;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\AiRouter\Domain\AiRouterAccount;
use Orbit\Extensions\AiRouter\Domain\AiRouterCache;
use Orbit\Extensions\AiRouter\Domain\AiRouterKeys;
use Orbit\Extensions\AiRouter\Domain\AiRouterModel;
use Orbit\Extensions\AiRouter\Domain\AiRouterSecrets;
use Orbit\Extensions\AiRouter\Domain\AiRouterSettings;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

/**
 * A Conn Server with the provider-instance routes of ADR 0274's Conn route contract, and CLIProxyAPI's key list. Conn keeps a
 * secret config field and a sensitive variable's value out of what it returns, as its client view does.
 */
final class RoutedClientWorld
{
    /** @var array<string, array<string, mixed>> */
    public array $conn = [];

    /** @var list<string> */
    public array $keys = ['anchor'];

    /** @var list<list<array<string, mixed>>> */
    public array $posts = [];

    public bool $route = true;

    /** True applies the next mutation and then loses its reply, as a dropped connection does. */
    public bool $dropReply = false;

    /** True refuses the next mutation before applying any of it, as a Conn Server that answers 503 does. */
    public bool $refuseNext = false;

    /** False answers the key list without `api-keys`, as a broken router might. */
    public bool $listShape = true;

    /** True answers the key list as a JSON object, `{"api-keys": {}}`. */
    public bool $listObject = false;

    /** @var array<string, string> */
    public array $secrets = [];

    public function fake(): void
    {
        Http::fake(function (Request $request) {
            if (str_starts_with($request->url(), 'http://10.44.0.3:8317/v0/management/api-keys')) {
                expect($request->header('Authorization'))->toBe(['Bearer management-key']);

                if ($request->method() === 'PUT') {
                    $this->keys = $request->data();
                }
                if ($request->method() === 'DELETE') {
                    $this->keys = array_values(array_diff($this->keys, [urldecode(explode('value=', $request->url())[1])]));
                }

                return Http::response($this->listObject ? ['api-keys' => new stdClass] : ($this->listShape ? ['api-keys' => $this->keys] : []));
            }
            expect($request->url())->toBe('http://10.44.0.9:3773/api/settings/provider-instances')
                ->and($request->header('Authorization'))->toBe(['Bearer host-session']);
            if (! $this->route) {
                return Http::response(['reason' => 'not_found'], 404);
            }
            if ($request->method() === 'POST' && $this->refuseNext) {
                $this->refuseNext = false;

                return Http::response(['reason' => 'engine_unavailable'], 503);
            }
            if ($request->method() === 'POST') {
                $this->posts[] = $request->data()['mutations'];
                foreach ($request->data()['mutations'] as $mutation) {
                    $this->conn[$mutation['instanceId']] = $this->store($mutation['instanceId'], $mutation['instance']);
                }
                if ($this->dropReply) {
                    $this->dropReply = false;

                    return Http::response(['reason' => 'gateway_timeout'], 504);
                }
            }

            return Http::response(['providerInstances' => (object) $this->conn]);
        });
    }

    /** @param array<string, mixed> $instance */
    private function store(string $id, array $instance): array
    {
        if (isset($instance['config']['apiKey'])) {
            $this->secrets[$id.'.apiKey'] = $instance['config']['apiKey'];
            unset($instance['config']['apiKey']);
        }
        foreach ($instance['environment'] ?? [] as $index => $variable) {
            if (($variable['sensitive'] ?? false) === true) {
                $this->secrets[$id.'.'.$variable['name']] = $variable['value'];
                unset($instance['environment'][$index]['value']);
            }
        }

        return $instance;
    }
}

function routedWorld(): array
{
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, AiRouterSettings::Enabled, '1');
    app(ExtensionStore::class)->set('ai-router', true);
    $settings->put($scope, AiRouterSettings::RouterUrl, 'http://10.44.0.3:8317');
    $settings->put($scope, AiRouterSettings::ManagementKey, 'management-key', SettingValueProtection::Secret);
    $settings->put($scope, AiRouterSettings::ClientKey, 'direct-client-key', SettingValueProtection::Secret);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'agent', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.9', 'wireguard_ip' => '10.44.0.9', 'user' => 'orbit']));
    NodeRole::query()->create(['node_id' => $node->id, 'role' => RoleName::Agent, 'status' => LifecycleStatus::Active]);
    ConnEnvironment::query()->create(['environment_id' => 'env-agent', 'label' => 'agent', 'url' => 'http://10.44.0.9:3773', 'node_id' => $node->id,
        'admin_session' => 'host-session', 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);
    routedTools($node);
    $world = new RoutedClientWorld;
    $world->fake();

    return [$node, $world];
}

/** The Node's claude, codex and agy release Tools at the recipe's versions, as their installs leave them. */
function routedTools(Node $node): void
{
    $agent = app(CurrentRecipe::class)->currentRecipe()->instances->agent;
    foreach (['claude-code' => ['release', 'claude-code'], 'codex' => ['release', 'codex'], 'antigravity' => ['release', 'antigravity']] as $package => [$name, $pin]) {
        $manager = ToolManagerRecord::query()->firstOrCreate(['node_id' => $node->id, 'name' => $name], ['status' => LifecycleStatus::Active]);
        Tool::query()->create(['node_id' => $node->id, 'tool_manager_id' => $manager->id, 'package' => $package, 'status' => ToolStatus::Installed,
            'desired_version' => $agent[$pin]->version, 'installed_version' => $agent[$pin]->version]);
    }
}

/** @param list<string> $providers */
function routedProviders(array $providers): void
{
    app(AiRouterSnapshotStore::class)->write(array_map(static fn (string $provider): AiRouterAccount => new AiRouterAccount(
        $provider.'-1', $provider, $provider, false, 'active', []), $providers), '2026-11-27T18:00:00Z',
        array_map(static fn (string $provider): AiRouterModel => new AiRouterModel($provider.'-model', $provider), $providers));
}

/** v1 installs no Conn Server and issues no key: a registered host server is all a Node needs. */
function runsOnKey(Node $node): void {}

/** The key every instance carries: the direct-client key CLIProxyAPI itself accepts, which setup stores. */
function clientKey(): ?string
{
    return app(SettingRepository::class)->get(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::ClientKey);
}

it('leaves a hand-made Node instances as they are, applies the managed ones beside them, and changes nothing the second time', function (): void {
    [$node, $world] = routedWorld();
    // The reference Node: a hand-made Antigravity instance with its key already in Conn's secrets, and a user's own Codex instance.
    $world->conn = [
        'antigravity' => ['driver' => 'antigravity', 'enabled' => true, 'environment' => [['name' => 'GOOGLE_GEMINI_BASE_URL', 'value' => 'http://10.44.0.3:8317']],
            'config' => ['binaryPath' => '/home/agent/.local/bin/agy', 'authMethod' => 'gemini-api-key']],
        'codex_work' => ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Work'],
    ];
    routedProviders(['claude', 'codex', 'antigravity', 'kimi']);
    // The Node already runs on its own key, so the converge goes on to its clients.
    runsOnKey($node);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied (skipped: kimi)')->assertSuccessful();

    $key = clientKey();
    expect($key)->toBeString()
        // The hand-made Antigravity instance routes through the router, but Orbit has no record of it: it stays as it is.
        ->and(array_column($world->posts[0], 'instanceId'))->toBe(['antigravity_orbit', 'claudeAgent', 'codex'])
        ->and($world->conn['codex_work'])->toBe(['driver' => 'codex', 'enabled' => true, 'displayName' => 'Work'])
        ->and($world->conn['antigravity']['config'])->toBe(['binaryPath' => '/home/agent/.local/bin/agy', 'authMethod' => 'gemini-api-key'])
        ->and($world->conn['antigravity_orbit']['config'])->toBe(['binaryPath' => '/opt/orbit-clients/bin/agy', 'authMethod' => 'gemini-api-key'])
        ->and($world->secrets)->toBe(['antigravity_orbit.apiKey' => $key, 'claudeAgent.ANTHROPIC_AUTH_TOKEN' => $key, 'codex.ORBIT_MODEL_KEY' => $key])
        ->and(json_encode($world->posts))->not->toContain('#orbit-model-key')
        ->and(RoutedClientInstance::owned($node->id, 'env-agent'))->toHaveKeys(['antigravity_orbit', 'claudeAgent', 'codex'])->toHaveCount(3);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: unchanged (skipped: kimi)')->assertSuccessful();

    expect($world->posts)->toHaveCount(1);
});

it('converges on a change of the routed providers: it disables only the owned instance and restores it', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    $world->conn = ['claudeMine' => ['driver' => 'claudeAgent', 'enabled' => true]];
    routedProviders(['claude', 'codex', 'antigravity']);
    $this->artisan('ai-router:client-converge')->assertSuccessful();

    $this->artisan('ai-router:client-converge', ['--changed' => true])->doesntExpectOutputToContain('agent:')->assertSuccessful();
    expect($world->posts)->toHaveCount(1);

    routedProviders(['claude', 'codex']);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();

    expect($world->posts[1])->toHaveCount(1)
        ->and($world->posts[1][0]['instanceId'])->toBe('antigravity')
        ->and($world->conn['antigravity']['enabled'])->toBeFalse()
        ->and($world->conn['claudeAgent']['enabled'])->toBeTrue()
        ->and($world->conn['claudeMine'])->toBe(['driver' => 'claudeAgent', 'enabled' => true])
        ->and(RoutedClientInstance::owned($node->id, 'env-agent')['antigravity'])->toBeNull();

    routedProviders(['claude', 'codex', 'antigravity']);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();

    expect(array_column($world->posts[2], 'instanceId'))->toBe(['antigravity'])
        ->and($world->conn['antigravity']['enabled'])->toBeTrue()
        ->and($world->conn['claudeAgent']['config']['binaryPath'])->toBe('/opt/orbit-clients/bin/claude');
});

it('changes nothing while the router has no snapshot', function (): void {
    [$node, $world] = routedWorld();
    $world->conn = ['codex' => ['driver' => 'codex', 'enabled' => true]];
    RoutedClientInstance::record($node->id, 'env-agent', ['codex' => 'applied']);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: failed')->assertFailed();

    expect($world->posts)->toBe([])->and($world->conn['codex']['enabled'])->toBeTrue();
});

it('changes nothing on a Conn Server without the provider-instance route', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    $world->route = false;
    routedProviders(['claude']);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: conn_update_required')->assertSuccessful();

    expect($world->posts)->toBe([])->and(RoutedClientInstance::owned($node->id, 'env-agent'))->toBe([]);
});

it('installs every routed CLI as a release Tool of the agent folder pin the containers run, one release run at a time', function (): void {
    Queue::fake();
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    SwampNodeFixture::ensure();
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, AiRouterSettings::Enabled, '1');
    app(ExtensionStore::class)->set('ai-router', true);
    $settings->put($scope, AiRouterSettings::RouterUrl, 'http://10.44.0.3:8317');
    $settings->put($scope, AiRouterSettings::ManagementKey, 'management-key', SettingValueProtection::Secret);
    $settings->put($scope, AiRouterSettings::ClientKey, 'direct-client-key', SettingValueProtection::Secret);
    Http::fake(['http://10.44.0.3:8317/v0/management/api-keys' => Http::response(['api-keys' => ['anchor']])]);
    routedProviders(['claude', 'codex', 'antigravity']);
    $agent = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'agent', 'public_ssh_host' => '192.0.2.70',
        'wireguard_ip' => '10.44.0.70', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:agent', 'ssh_host_key_type' => 'ssh-ed25519',
        'ssh_host_key' => 'agent-key', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $agent->roles()->create(['role' => RoleName::Agent, 'status' => LifecycleStatus::Active]);
    // Its Conn Server is installed, on its key, registered and with the provider-instance route: only the CLIs are missing.
    runsOnKey($agent);
    ConnEnvironment::query()->create(['environment_id' => 'env-agent', 'label' => 'agent', 'url' => 'http://10.44.0.70:3773', 'node_id' => $agent->id,
        'admin_session' => 'host-session', 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);
    Http::fake(['http://10.44.0.70:3773/*' => Http::response(['providerInstances' => new stdClass])]);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: clis_installing (agy, claude, codex)')->assertSuccessful();

    // claude and codex wait: one release run per Node holds the release lock at a time.
    $release = static fn (): array => Operation::query()->where('kind', 'tool.release')->orderBy('id')->get()
        ->map(fn (Operation $operation): array => [$operation->input['package'], $operation->input['desired_version']])->all();
    $agy = app(CurrentRecipe::class)->currentRecipe()->instances->agent['antigravity'];
    expect($release())->toBe([['antigravity', $agy->version]])
        ->and(Operation::query()->where('kind', 'tool.release')->sole()->input['release'])->toMatchArray([
            'url' => $agy->artifact->location,
            'checksum' => 'sha256:'.$agy->artifact->digest, 'bin' => 'agy', 'source' => $agy->bin['agy'],
            'root' => '/opt/orbit-clients/antigravity', 'link' => '/opt/orbit-clients/bin/agy'])
        ->and(Operation::query()->where('kind', 'tool.install')->exists())->toBeFalse();

    Operation::query()->where('kind', 'tool.release')->update(['status' => 'succeeded', 'lock_key' => null]);
    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: clis_installing')->assertSuccessful();

    $claude = app(CurrentRecipe::class)->currentRecipe()->instances->agent['claude-code'];
    expect($release()[1])->toBe(['claude-code', $claude->version])
        ->and(Operation::query()->where('kind', 'tool.release')->orderByDesc('id')->first()->input['release'])->toMatchArray([
            'url' => $claude->artifact->location, 'checksum' => 'sha512:'.$claude->artifact->digest, 'bin' => 'claude',
            'source' => 'package/claude', 'link' => '/opt/orbit-clients/bin/claude']);
});

it('sends Codex the key through its model provider and Claude through its environment, from the shared rules', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    routedProviders(['claude', 'codex']);
    $this->artisan('ai-router:client-converge')->assertSuccessful();

    // Conn splits the one string into the arguments it appends to `codex app-server`.
    expect(CodexLaunchArgs::split($world->conn['codex']['config']['launchArgs']))->toBe(['-c', 'model_provider="orbit"', '-c', 'model_providers.orbit.name="Orbit"',
        '-c', 'model_providers.orbit.base_url="http://10.44.0.3:8317/v1"', '-c', 'model_providers.orbit.env_key="ORBIT_MODEL_KEY"',
        '-c', 'model_providers.orbit.wire_api="responses"', '-c', 'model_providers.orbit.supports_websockets=false'])
        ->and($world->secrets['codex.ORBIT_MODEL_KEY'])->toBe(clientKey())
        ->and(array_column($world->conn['claudeAgent']['environment'], 'name'))->toBe(['ANTHROPIC_BASE_URL', 'ANTHROPIC_AUTH_TOKEN']);
});

it('starts a pass when a pool leaves though its model IDs stay, and when an agent Node joins', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    app(AiRouterSnapshotStore::class)->write([new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', []),
        new AiRouterAccount('codex-1', 'codex', 'codex', false, 'active', [])], '2026-11-27T18:00:00Z',
        [new AiRouterModel('claude-model', 'claude'), new AiRouterModel('codex-model', 'codex')]);
    $this->artisan('ai-router:client-converge')->assertSuccessful();
    $this->artisan('ai-router:client-converge', ['--changed' => true])->doesntExpectOutputToContain('agent:')->assertSuccessful();

    app(AiRouterSnapshotStore::class)->write([new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', [])], '2026-11-27T18:01:00Z',
        [new AiRouterModel('claude-model', 'claude'), new AiRouterModel('codex-model', 'codex')]);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();

    $other = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'second', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.10', 'wireguard_ip' => '10.44.0.10', 'user' => 'orbit']));
    NodeRole::query()->create(['node_id' => $other->id, 'role' => RoleName::Agent, 'status' => LifecycleStatus::Active]);
    // A Node with the role but no registered host Conn Server: v1 installs none, so it waits for one and changes nothing.
    Artisan::call('ai-router:client-converge', ['--changed' => true]);
    expect(Artisan::output())->toContain('second: conn_not_registered')->toContain('agent: unchanged');
});

it('names no CLI in an instance before its Tool is installed at the version it desires', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    routedProviders(['claude', 'antigravity']);
    Tool::query()->where('package', 'antigravity')->update(['status' => ToolStatus::Installing, 'installed_version' => null]);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: clis_installing (agy)')->assertSuccessful();

    expect($world->posts)->toBe([]);
});

it('gives a replacement Conn Server no ownership of the instances the one before it held', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    routedProviders(['codex']);
    // The earlier registration owned `codex`; the server now registered holds a user's own `codex`.
    RoutedClientInstance::record($node->id, 'env-before', ['codex' => 'applied-before']);
    $world->conn = ['codex' => ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine']];

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();

    expect($world->conn['codex'])->toBe(['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine'])
        ->and($world->conn['codex_orbit']['enabled'])->toBeTrue()
        ->and(RoutedClientInstance::owned($node->id, 'env-agent'))->toHaveKey('codex_orbit');
});

it('changes nothing on a snapshot with a collection time but malformed accounts', function (): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    routedProviders(['codex']);
    $this->artisan('ai-router:client-converge')->assertSuccessful();
    app(AiRouterCache::class)->put(AiRouterKeys::Snapshot, json_encode(['collected_at' => '2026-11-27T19:00:00Z', 'accounts' => 'broken', 'providers' => [], 'models' => []]));

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: failed')->assertFailed();

    expect($world->conn['codex']['enabled'])->toBeTrue()->and($world->posts)->toHaveCount(1);
});

it('puts the key only in the secret fields of the mapping, never in a field a user added to an owned instance', function (): void {
    [$node, $world] = routedWorld();
    RoutedClientInstance::record($node->id, 'env-agent', ['claudeAgent' => 'earlier']);
    $world->conn = ['claudeAgent' => ['driver' => 'claudeAgent', 'enabled' => true, 'displayName' => InstanceContainer::ModelKeyValue,
        'environment' => [['name' => 'ANTHROPIC_BASE_URL', 'value' => 'http://10.44.0.3:8317'], ['name' => 'NOTE', 'value' => InstanceContainer::ModelKeyValue]]]];
    routedProviders(['claude']);
    runsOnKey($node);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: applied')->assertSuccessful();

    $key = clientKey();
    expect($world->conn['claudeAgent']['displayName'])->toBe(InstanceContainer::ModelKeyValue)
        ->and(array_column($world->conn['claudeAgent']['environment'], 'value', 'name')['NOTE'])->toBe(InstanceContainer::ModelKeyValue)
        ->and($world->secrets['claudeAgent.ANTHROPIC_AUTH_TOKEN'])->toBe($key);
});

it('issues no key to a Conn Server that answers an instance as null', function (): void {
    [$node, $world] = routedWorld();
    $world->conn = ['codex' => null];
    routedProviders(['codex']);
    runsOnKey($node);
    $before = clientKey();

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: conn_unreadable')->assertSuccessful();

    expect(clientKey())->toBe($before)->and($world->posts)->toBe([]);
});

it('keeps a Node whose personal instances hold both IDs pending, so the next changed tick tries it again', function (): void {
    [$node, $world] = routedWorld();
    $world->conn = ['codex' => ['driver' => 'codex', 'enabled' => true], 'codex_orbit' => ['driver' => 'codex', 'enabled' => true]];
    routedProviders(['codex']);
    runsOnKey($node);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: instance_conflict')->assertSuccessful();
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutputToContain('agent: instance_conflict')->assertSuccessful();
});

it('wakes the changed tick when the Node registers a replacement Conn Server', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude']);
    runsOnKey($node);
    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();
    $this->artisan('ai-router:client-converge', ['--changed' => true])->doesntExpectOutputToContain('agent:')->assertSuccessful();
    ConnEnvironment::query()->where('environment_id', 'env-agent')->delete();
    ConnEnvironment::query()->create(['environment_id' => 'env-new', 'label' => 'agent', 'url' => 'http://10.44.0.9:3773', 'node_id' => $node->id,
        'admin_session' => 'host-session', 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);

    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutputToContain('agent: ')->assertSuccessful();

    expect(RoutedClientInstance::owned($node->id, 'env-new'))->toHaveKey('claudeAgent_orbit');
});

it('changes nothing on a snapshot whose accounts are an object, or an account row without its ID and label', function (string $snapshot): void {
    [$node, $world] = routedWorld();
    runsOnKey($node);
    routedProviders(['codex']);
    $this->artisan('ai-router:client-converge')->assertSuccessful();
    app(AiRouterCache::class)->put(AiRouterKeys::Snapshot, $snapshot);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: failed')->assertFailed();

    expect($world->conn['codex']['enabled'])->toBeTrue()->and($world->posts)->toHaveCount(1);
})->with([
    'accounts as an object' => '{"collected_at": "2026-11-27T19:00:00Z", "accounts": {}, "providers": [], "models": []}',
    'an account without ID or label' => '{"collected_at": "2026-11-27T19:00:00Z", "accounts": [{"provider": "codex"}], "providers": [], "models": []}',
    'a published Codex pool without its accounts' => '{"collected_at": "2026-11-27T19:00:00Z", "accounts": [], "providers": [{"provider": "codex"}], "models": []}',
]);

it('puts the key into no config field a user gave an owned Codex instance', function (): void {
    [$node, $world] = routedWorld();
    RoutedClientInstance::record($node->id, 'env-agent', ['codex' => 'earlier']);
    $world->conn = ['codex' => ['driver' => 'codex', 'enabled' => true,
        'config' => ['launchArgs' => ['-c', 'openai_base_url="http://10.44.0.3:8317/v1"'], 'apiKey' => InstanceContainer::ModelKeyValue]]];
    routedProviders(['codex']);
    runsOnKey($node);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: applied')->assertSuccessful();

    expect($world->secrets['codex.apiKey'])->toBe(InstanceContainer::ModelKeyValue)->and($world->secrets['codex.ORBIT_MODEL_KEY'])->toBe(clientKey());
});

it('writes to the newest registration at the managed address while the retired one is still recorded', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude']);
    runsOnKey($node);
    ConnEnvironment::query()->where('environment_id', 'env-agent')->update(['registered_at' => now()->subDay()]);
    ConnEnvironment::query()->create(['environment_id' => 'env-new', 'label' => 'agent', 'url' => 'http://10.44.0.9:3773', 'node_id' => $node->id,
        'admin_session' => 'host-session', 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: applied')->assertSuccessful();

    expect(RoutedClientInstance::owned($node->id, 'env-new'))->toHaveKey('claudeAgent')
        ->and(RoutedClientInstance::owned($node->id, 'env-agent'))->toBe([]);
});

it('applies only the CLIs the role selects, skips a selected one the router does not serve, and disables one taken out of clients', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude', 'codex']);
    $select = fn (array $clients) => app(RecordAgentClientsAction::class)->execute($node, $clients);

    $select(['claude', 'codex', 'antigravity']);
    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied (skipped: antigravity: not_routed)')->assertSuccessful();
    expect(array_keys($world->conn))->toBe(['claudeAgent', 'codex']);

    $select(['claude']);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();
    expect([$world->conn['claudeAgent']['enabled'], $world->conn['codex']['enabled']])->toBe([true, false]);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: unchanged')->assertSuccessful();
});

it('skips a selected grok, whose release ships only a compressed binary, and keeps its instance shape for the Conn grok driver', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['grok', 'claude']);
    app(RecordAgentClientsAction::class)->execute($node, ['grok', 'claude']);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied (skipped: grok: grok_binary_compressed)')->assertSuccessful();

    expect(array_keys($world->conn))->toBe(['claudeAgent']);
    // The shape the Conn grok driver takes, kept in the mapping: seen here as the disabled instance of a grok the router stopped routing.
    routedProviders(['claude']);
    $profile = app(RoutedAgentClients::class)->profile($node);
    expect(Operation::query()->where('kind', 'tool.release')->where('input->package', 'grok')->exists())->toBeFalse()
        ->and($profile->retired['grok'])->toBe(['driver' => 'grok', 'enabled' => false, 'environment' => [
            ['name' => 'GROK_MODELS_BASE_URL', 'value' => 'http://10.44.0.3:8317/v1', 'sensitive' => false],
            ['name' => 'XAI_API_KEY', 'value' => '#orbit-model-key', 'sensitive' => true]], 'config' => ['binaryPath' => '/opt/orbit-clients/bin/grok']]);
});
it('applies a CLI added to clients on the role and disables only the owned instance of one taken out, keeping its Tool', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude', 'codex']);
    $select = fn (array $clients) => app(AdmitNodeRoleOperationAction::class)->add($node, RoleName::Agent, true, agentClients: $clients);

    $select(['claude']);
    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();
    expect(array_keys($world->conn))->toBe(['claudeAgent']);

    // Added: codex applies on the next changed tick.
    $update = $select(['claude', 'codex']);
    expect([$update->kind, $update->status->value])->toBe(['node.role_converge', 'succeeded']);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();
    expect([$world->conn['claudeAgent']['enabled'], $world->conn['codex']['enabled']])->toBe([true, true]);

    // Taken out: only its Orbit-owned instance is disabled, and its Tool stays installed.
    $select(['codex']);
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();
    expect([$world->conn['claudeAgent']['enabled'], $world->conn['codex']['enabled']])->toBe([false, true])
        ->and(Tool::query()->where('package', 'claude-code')->sole()->status)->toBe(ToolStatus::Installed)
        ->and(Operation::query()->where('kind', 'tool.remove')->exists())->toBeFalse();
});

it('sends the direct-client key CLIProxyAPI accepts, never the container task key or the guard anchor, and writes nothing without it', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude', 'codex']);
    $secrets = app(AiRouterSecrets::class);

    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();

    expect($world->secrets)->toBe(['claudeAgent.ANTHROPIC_AUTH_TOKEN' => 'direct-client-key', 'codex.ORBIT_MODEL_KEY' => 'direct-client-key'])
        ->and(array_values($world->secrets))->not->toContain($secrets->task())->not->toContain($secrets->anchor('http://10.44.0.3:8317'));

    app(SettingRepository::class)->delete(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::ClientKey);
    routedProviders(['claude', 'codex', 'antigravity']);
    $posts = count($world->posts);
    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: router_client_key_missing')->assertSuccessful();

    expect($world->posts)->toHaveCount($posts);
});

it('wakes the changed tick when the direct-client key changes, and stays quiet when the same key is saved again', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude']);
    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();
    $save = fn (string $key) => app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::ClientKey, $key, SettingValueProtection::Secret);

    $save('direct-client-key');
    $this->artisan('ai-router:client-converge', ['--changed' => true])->doesntExpectOutputToContain('agent:')->assertSuccessful();

    $save('rotated-client-key');
    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();

    expect($world->secrets['claudeAgent.ANTHROPIC_AUTH_TOKEN'])->toBe('rotated-client-key');
});

it('keeps ownership of an instance whose create Conn applied but whose reply was lost, and can disable it later', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['codex']);
    $world->dropReply = true;

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: failed')->assertFailed();
    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: ')->assertSuccessful();

    expect(array_keys($world->conn))->toBe(['codex'])->and(RoutedClientInstance::owned($node->id, 'env-agent'))->toHaveKey('codex');

    routedProviders(['claude']);
    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: ')->assertSuccessful();
    expect($world->conn['codex']['enabled'])->toBeFalse();
});

it('keeps ownership of the instance beside a personal one when the reply to its create was lost', function (): void {
    [$node, $world] = routedWorld();
    $world->conn = ['codex' => ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine']];
    routedProviders(['codex']);
    $world->dropReply = true;

    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: failed')->assertFailed();
    $this->artisan('ai-router:client-converge')->expectsOutputToContain('agent: ')->assertSuccessful();

    expect(RoutedClientInstance::owned($node->id, 'env-agent'))->toHaveKey('codex_orbit')->not->toHaveKey('codex')
        ->and($world->conn['codex'])->toBe(['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine']);
});

it('sends a rotated key again when Conn refused the write before applying it, and records it only once a write succeeds', function (): void {
    [$node, $world] = routedWorld();
    routedProviders(['claude']);
    $this->artisan('ai-router:client-converge')->expectsOutput('agent: applied')->assertSuccessful();
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::ClientKey, 'rotated-client-key', SettingValueProtection::Secret);
    $world->refuseNext = true;

    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutputToContain('agent: failed')->assertFailed();
    expect($world->secrets['claudeAgent.ANTHROPIC_AUTH_TOKEN'])->toBe('direct-client-key');

    $this->artisan('ai-router:client-converge', ['--changed' => true])->expectsOutput('agent: applied')->assertSuccessful();
    expect($world->secrets['claudeAgent.ANTHROPIC_AUTH_TOKEN'])->toBe('rotated-client-key');
});
