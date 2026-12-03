<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceContainer;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Orbit\Extensions\AiRouter\Domain\AiRouterAccount;
use Orbit\Extensions\AiRouter\Domain\AiRouterClientMap;
use Orbit\Extensions\AiRouter\Domain\AiRouterModel;
use Orbit\Extensions\AiRouter\Domain\AiRouterSettings;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;

uses(LazilyRefreshDatabase::class);

function routedNode(int $id): Node
{
    $node = new Node;
    $node->id = $id;
    $node->platform = 'linux';
    $node->architecture = 'x86_64';

    return $node;
}

/** @param list<string> $providers */
function routedSnapshot(array $providers): void
{
    app(AiRouterSnapshotStore::class)->write(array_map(static fn (string $provider): AiRouterAccount => new AiRouterAccount(
        $provider.'-1', $provider, $provider, false, 'active', []), $providers), '2026-11-27T18:00:00Z', []);
}

it('binds the one mapping for core', function (): void {
    expect(app(RoutedAgentClients::class))->toBeInstanceOf(AiRouterClientMap::class);
});

it('gives a container the provider instances it always had', function (): void {
    $clients = app(RoutedAgentClients::class);
    $key = InstanceContainer::ModelKeyValue;
    $antigravity = ['antigravity' => ['driver' => 'antigravity', 'enabled' => true, 'config' => ['authMethod' => 'gemini-api-key', 'apiKey' => $key]]];
    $copy = [
        'claudeLow' => ['driver' => 'claudeAgent', 'displayName' => 'Claude, low effort', 'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => 'low']]],
        'claudeMedium' => ['driver' => 'claudeAgent', 'displayName' => 'Claude, medium effort', 'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => 'medium']]],
        'claudeHigh' => ['driver' => 'claudeAgent', 'displayName' => 'Claude, high effort', 'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => 'high']]],
        'claudeXhigh' => ['driver' => 'claudeAgent', 'displayName' => 'Claude, xhigh effort', 'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => 'xhigh']]],
        'claudeMax' => ['driver' => 'claudeAgent', 'displayName' => 'Claude, max effort', 'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => 'max']]],
        'codexLow' => ['driver' => 'codex', 'displayName' => 'Codex, low effort'],
        'codexMedium' => ['driver' => 'codex', 'displayName' => 'Codex, medium effort'],
        'codexHigh' => ['driver' => 'codex', 'displayName' => 'Codex, high effort'],
        'codexXhigh' => ['driver' => 'codex', 'displayName' => 'Codex, xhigh effort'],
        'codexMax' => ['driver' => 'codex', 'displayName' => 'Codex, max effort'],
        'codexUltra' => ['driver' => 'codex', 'displayName' => 'Codex, ultra effort'],
    ];

    // The settings file holds the JSON of these arrays, so the key order is part of the output.
    expect(json_encode($clients->containerInstances(true, true, $key)))->toBe(json_encode([...$copy, ...$antigravity]))
        ->and(json_encode($clients->containerInstances(true, false, $key)))->toBe(json_encode($copy))
        ->and(json_encode($clients->containerInstances(false, true, $key)))->toBe(json_encode($antigravity))
        ->and($clients->containerInstances(false, false, $key))->toBe([])
        ->and($clients->containerGeminiEnvironment('http://10.253.0.1:8319'))->toBe("GOOGLE_GEMINI_BASE_URL=http://10.253.0.1:8319\n");
});

it('profiles the routed providers that have a Conn client and skips the rest', function (): void {
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::RouterUrl, 'http://10.44.0.3:8317/');
    routedSnapshot(['kimi', 'codex', 'antigravity', 'grok', 'claude']);

    $profile = app(RoutedAgentClients::class)->profile(routedNode(7));
    $key = InstanceContainer::ModelKeyValue;
    $pins = app(CurrentRecipe::class)->currentRecipe()->instances->agent;

    expect($profile->origin)->toBe('http://10.44.0.3:8317')
        ->and($profile->keyReference)->toBe('ai_router.client_key')
        ->and($profile->providers)->toBe(['antigravity', 'claude', 'codex'])
        ->and($profile->skipped)->toBe(['kimi'])->and($profile->unavailable)->toBe(['grok' => 'grok_binary_compressed'])
        ->and($profile->clis)->toBe([
            ['tool' => 'antigravity', 'bin' => 'agy', 'path' => '/opt/orbit-clients/bin/agy', 'manager' => 'release', 'package' => 'antigravity', 'version' => $pins['antigravity']->version],
            ['tool' => 'claude-code', 'bin' => 'claude', 'path' => '/opt/orbit-clients/bin/claude', 'manager' => 'release', 'package' => 'claude-code', 'version' => $pins['claude-code']->version],
            ['tool' => 'codex', 'bin' => 'codex', 'path' => '/opt/orbit-clients/bin/codex', 'manager' => 'release', 'package' => 'codex', 'version' => $pins['codex']->version],
        ])
        ->and($profile->instances)->toBe([
            'antigravity' => ['driver' => 'antigravity', 'enabled' => true,
                'environment' => [['name' => 'GOOGLE_GEMINI_BASE_URL', 'value' => 'http://10.44.0.3:8317']],
                'config' => ['binaryPath' => '/opt/orbit-clients/bin/agy', 'authMethod' => 'gemini-api-key', 'apiKey' => $key]],
            'claudeAgent' => ['driver' => 'claudeAgent', 'enabled' => true,
                'environment' => [['name' => 'ANTHROPIC_BASE_URL', 'value' => 'http://10.44.0.3:8317'], ['name' => 'ANTHROPIC_AUTH_TOKEN', 'value' => $key, 'sensitive' => true]],
                'config' => ['binaryPath' => '/opt/orbit-clients/bin/claude']],
            'codex' => ['driver' => 'codex', 'enabled' => true, 'environment' => [['name' => 'ORBIT_MODEL_KEY', 'value' => $key, 'sensitive' => true]],
                'config' => ['binaryPath' => '/opt/orbit-clients/bin/codex', // One string, as Conn reads it: a list is ignored and Codex then calls OpenAI.
                    'launchArgs' => '-c \'model_provider="orbit"\' -c \'model_providers.orbit.name="Orbit"\' -c \'model_providers.orbit.base_url="http://10.44.0.3:8317/v1"\''
                    .' -c \'model_providers.orbit.env_key="ORBIT_MODEL_KEY"\' -c \'model_providers.orbit.wire_api="responses"\' -c model_providers.orbit.supports_websockets=false']],
        ]);
});

it('changes the profile digest only when the routed providers change', function (): void {
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::RouterUrl, 'http://10.44.0.3:8317');
    $clients = app(RoutedAgentClients::class);
    routedSnapshot(['claude', 'codex', 'antigravity', 'kimi']);
    $all = $clients->profile(routedNode(7))->digest();
    routedSnapshot(['antigravity', 'codex', 'claude', 'kimi']);
    $same = $clients->profile(routedNode(7))->digest();
    routedSnapshot(['claude', 'codex', 'kimi']);
    $removed = $clients->profile(routedNode(7));

    expect($same)->toBe($all)
        ->and($removed->digest())->not->toBe($all)
        ->and(array_keys($removed->instances))->toBe(['claudeAgent', 'codex']);
});

it('refuses a profile before the router is set up', function (): void {
    app(RoutedAgentClients::class)->profile(routedNode(7));
})->throws(ResourceOperationException::class, 'ai-router:setup');

it('reaches a router recorded with a collector-local URL, or with a management path, at its own origin', function (): void {
    $router = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'services', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.3', 'wireguard_ip' => '10.44.0.3', 'user' => 'orbit']));
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, AiRouterSettings::NodeId, (string) $router->id);
    $settings->put($scope, AiRouterSettings::RouterUrl, 'http://127.0.0.1:8317/v0/management');
    routedSnapshot(['claude']);

    expect(app(RoutedAgentClients::class)->profile(routedNode(7))->origin)->toBe('http://10.44.0.3:8317')
        ->and(app(AiRouterState::class)->reachableOrigin())->toBe('http://10.44.0.3:8317');
});

it('skips every CLI on a platform the release manager does not run on', function (): void {
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::RouterUrl, 'http://10.44.0.3:8317');
    routedSnapshot(['claude', 'codex', 'antigravity']);
    $mac = routedNode(8);
    $mac->platform = 'macos';
    $mac->architecture = 'arm64';
    $mac->user = 'nick';

    $profile = app(RoutedAgentClients::class)->profile($mac);

    expect($profile->providers)->toBe([])
        ->and($profile->unavailable)->toBe(['antigravity' => 'cli_unavailable_on_platform', 'claude' => 'cli_unavailable_on_platform', 'codex' => 'cli_unavailable_on_platform'])
        ->and($profile->instances)->toBe([])->and($profile->clis)->toBe([]);
});

it('changes the routing digest when a pool leaves or a model changes owner, from the snapshots the collector produces', function (): void {
    $fixture = json_decode((string) file_get_contents(base_path('extensions/ai-router/agent/tests/fixtures/snapshot-pools-and-models.json')), true, flags: JSON_THROW_ON_ERROR);
    $digest = function (array $case): string {
        app(AiRouterSnapshotStore::class)->write(array_map(static fn (array $account): AiRouterAccount => new AiRouterAccount(
            $account['id'], $account['provider'], $account['label'], $account['disabled'], $account['status'], $account['windows']), $case['accounts']),
            '2026-11-27T18:00:00Z', array_map(static fn (array $model): AiRouterModel => new AiRouterModel($model['id'], $model['provider']), $case['models']));

        return app(RoutedAgentClients::class)->routingDigest();
    };

    $before = $digest($fixture['before']);

    expect($digest($fixture['pool_left']))->not->toBe($before)
        ->and($digest($fixture['model_moved']))->not->toBe($before)
        ->and($digest($fixture['before']))->toBe($before);
});

it('keeps the brackets of an IPv6 router address', function (): void {
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), AiRouterSettings::RouterUrl, 'http://[fd00::17]:8317');

    expect(app(AiRouterState::class)->reachableOrigin())->toBe('http://[fd00::17]:8317');
});

it('keeps the direct-client key that setup stores, keeps it on a setup without one, and drops it with the router', function (): void {
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'router', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.3', 'wireguard_ip' => '10.44.0.3', 'user' => 'orbit']));
    $state = app(AiRouterState::class);
    $clients = app(RoutedAgentClients::class);

    expect($clients->clientKey())->toBeNull();
    $state->enable($node->id, 'default', 'http://10.44.0.3:8317', 'management', 'read', 'control', 'direct-client-key');
    $state->enable($node->id, 'default', 'http://10.44.0.3:8317', 'management', 'read', 'control');
    expect($clients->clientKey())->toBe('direct-client-key');

    $state->disable();
    expect($clients->clientKey())->toBeNull();
});

it('lists offered models per provider from the authoritative router snapshot, and returns null without one', function (): void {
    $clients = app(RoutedAgentClients::class);
    expect($clients->offeredModels())->toBeNull();

    app(AiRouterSnapshotStore::class)->write(
        [
            new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', []),
            new AiRouterAccount('codex-1', 'codex', 'codex', false, 'active', []),
        ],
        '2026-12-01T00:00:00Z',
        [
            new AiRouterModel('claude-sonnet-5-5', 'claude'),
            new AiRouterModel('claude-opus-5-5', 'claude'),
            new AiRouterModel('claude-opus-5-5', 'claude'),
        ],
    );

    expect($clients->offeredModels())->toBe([
        'claude' => ['claude-opus-5-5', 'claude-sonnet-5-5'],
        'codex' => [],
    ]);

    // Excludes models whose provider pool left, and maps `google`-owned models onto an active `antigravity` pool.
    app(AiRouterSnapshotStore::class)->write(
        [new AiRouterAccount('ag-1', 'antigravity', 'ag', false, 'active', [])],
        '2026-12-01T00:01:00Z',
        [new AiRouterModel('gemini-4-neon', 'google'), new AiRouterModel('gpt-6.1-sol', 'codex')],
    );

    expect($clients->offeredModels())->toBe([
        'antigravity' => ['gemini-4-neon'],
    ]);
});
