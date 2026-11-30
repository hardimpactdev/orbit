<?php

declare(strict_types=1);

use App\Domain\RoutedClients\CodexLaunchArgs;
use App\Domain\RoutedClients\RoutedClientPlan;
use App\Domain\RoutedClients\RoutedClientProfile;

const RouterOrigin = 'http://10.44.0.3:8317';

/** @param array<string, array<string, mixed>> $instances */
function routedProfile(array $instances, array $retired = []): RoutedClientProfile
{
    return new RoutedClientProfile(RouterOrigin, 'ai_router.client_key', array_keys($instances), [], $instances, ['kimi'], $retired);
}

function routedDigest(array $instance, string $key = 'key-1'): string
{
    return hash('sha256', json_encode($instance, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n".$key);
}

$codex = ['driver' => 'codex', 'enabled' => true, 'environment' => [['name' => 'ORBIT_MODEL_KEY', 'value' => '#orbit-model-key', 'sensitive' => true]],
    'config' => ['binaryPath' => '/usr/local/bin/codex', 'launchArgs' => CodexLaunchArgs::join(['-c', 'model_provider="orbit"', '-c', 'model_providers.orbit.base_url="'.RouterOrigin.'/v1"'])]];
$agy = ['driver' => 'antigravity', 'enabled' => true, 'environment' => [['name' => 'GOOGLE_GEMINI_BASE_URL', 'value' => RouterOrigin]],
    'config' => ['binaryPath' => '/opt/orbit-clients/bin/agy', 'authMethod' => 'gemini-api-key', 'apiKey' => '#orbit-model-key']];
/** Conn's client view of an instance: no secret config field and no value of a sensitive variable. */
$view = static function (array $instance): array {
    unset($instance['config']['apiKey']);
    $instance['environment'] = array_map(static fn (array $v): array => ($v['sensitive'] ?? false) ? array_diff_key($v, ['value' => true]) : $v, $instance['environment'] ?? []);

    return $instance;
};

it('leaves a hand-made routed instance and a user instance at profile IDs and other instances alone, and applies the managed ones beside them', function () use ($codex, $agy): void {
    $current = [
        'antigravity' => ['driver' => 'antigravity', 'enabled' => true, 'environment' => [['name' => 'GOOGLE_GEMINI_BASE_URL', 'value' => RouterOrigin]],
            'config' => ['binaryPath' => '/home/agent/.local/bin/agy', 'authMethod' => 'gemini-api-key']],
        'codex' => ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine', 'config' => ['model' => 'gpt-personal']],
        'codex_work' => ['driver' => 'codex', 'enabled' => true],
    ];
    $plan = RoutedClientPlan::for(routedProfile(['antigravity' => $agy, 'codex' => $codex]), $current, [], 'key-1');

    expect($plan->mutations)->toBe([['operation' => 'upsert', 'instanceId' => 'antigravity_orbit', 'instance' => $agy, 'secrets' => ['environment' => [], 'config' => ['apiKey']]],
        ['operation' => 'upsert', 'instanceId' => 'codex_orbit', 'instance' => $codex, 'secrets' => ['environment' => ['ORBIT_MODEL_KEY'], 'config' => []]]])
        ->and($plan->conflicts)->toBe([])
        ->and($plan->owned)->toBe(['antigravity_orbit' => routedDigest($agy), 'codex_orbit' => routedDigest($codex)]);
});

it('plans nothing on a second converge with the same key, though Conn keeps the key out of its settings', function () use ($codex, $agy, $view): void {
    $profile = routedProfile(['antigravity' => $agy, 'codex' => $codex]);
    $first = RoutedClientPlan::for($profile, [], [], 'key-1');
    $held = ['antigravity' => [...$view($agy), 'extra' => 'Conn adds it'], 'codex' => $view($codex)];

    $second = RoutedClientPlan::for($profile, $held, $first->owned, 'key-1');

    expect($second->mutations)->toBe([])->and($second->owned)->toBe($first->owned);
});

it('upserts again when the router key changes or Conn no longer holds a managed field as set', function () use ($codex, $view): void {
    $profile = routedProfile(['codex' => $codex]);
    $owned = ['codex' => routedDigest($codex)];
    $rotated = RoutedClientPlan::for($profile, ['codex' => $view($codex)], $owned, 'key-2');
    $moved = RoutedClientPlan::for($profile, ['codex' => [...$view($codex), 'config' => [...$codex['config'], 'binaryPath' => '/missing']]], $owned, 'key-1');
    $off = RoutedClientPlan::for($profile, ['codex' => [...$view($codex), 'enabled' => false]], $owned, 'key-1');

    expect(array_column($rotated->mutations, 'instanceId'))->toBe(['codex'])
        ->and($rotated->owned['codex'])->toBe(routedDigest($codex, 'key-2'))
        ->and(array_column($moved->mutations, 'instanceId'))->toBe(['codex'])
        ->and(array_column($off->mutations, 'instanceId'))->toBe(['codex']);
});

it('disables an owned instance whose provider left with its whole instance, key included, and restores it', function () use ($codex, $agy, $view): void {
    $retired = ['codex' => [...$codex, 'enabled' => false]];
    $owned = ['antigravity' => routedDigest($agy), 'codex' => routedDigest($codex)];
    $current = ['antigravity' => $view($agy), 'codex' => $view($codex), 'claudeMine' => ['driver' => 'claudeAgent', 'enabled' => true]];

    $removed = RoutedClientPlan::for(routedProfile(['antigravity' => $agy], $retired), $current, $owned, 'key-1');
    $again = RoutedClientPlan::for(routedProfile(['antigravity' => $agy], $retired), [...$current, 'codex' => [...$view($codex), 'enabled' => false]], $removed->owned, 'key-1');
    $restored = RoutedClientPlan::for(routedProfile(['antigravity' => $agy, 'codex' => $codex]), [...$current, 'codex' => [...$view($codex), 'enabled' => false]], $removed->owned, 'key-1');

    expect($removed->mutations)->toBe([['operation' => 'upsert', 'instanceId' => 'codex', 'instance' => $retired['codex'], 'secrets' => ['environment' => ['ORBIT_MODEL_KEY'], 'config' => []]]])
        ->and($removed->mutations[0]['instance']['environment'][0]['value'])->toBe('#orbit-model-key')
        ->and($removed->owned)->toBe(['antigravity' => routedDigest($agy), 'codex' => null])
        ->and($again->mutations)->toBe([])
        ->and($restored->mutations)->toBe([['operation' => 'upsert', 'instanceId' => 'codex', 'instance' => $codex, 'secrets' => ['environment' => ['ORBIT_MODEL_KEY'], 'config' => []]]]);
});

it('never takes a personal instance for its route, and keeps the settings a user added to an owned one', function () use ($codex): void {
    // A personal Codex instance with an Anthropic variable for another purpose, and launch arguments naming another server.
    $personal = ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine', 'environment' => [['name' => 'ANTHROPIC_BASE_URL', 'value' => RouterOrigin]],
        'config' => ['launchArgs' => ['-c', 'openai_base_url="https://other.example/v1"']]];
    $handMade = ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Router', 'environment' => [['name' => 'EXTRA', 'value' => '1']],
        'config' => ['launchArgs' => ['-c', 'openai_base_url="'.RouterOrigin.'/v1"'], 'model' => 'gpt-mine']];

    $taken = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $personal], [], 'key-1');
    $adopted = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $handMade], ['codex' => 'earlier'], 'key-1');
    $full = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $personal, 'codex_orbit' => $personal], [], 'key-1');

    expect(array_column($taken->mutations, 'instanceId'))->toBe(['codex_orbit'])
        ->and($adopted->mutations[0]['instance']['displayName'])->toBe('Router')
        ->and($adopted->mutations[0]['instance']['config']['model'])->toBe('gpt-mine')
        ->and(array_column($adopted->mutations[0]['instance']['environment'], 'name'))->toBe(['ORBIT_MODEL_KEY', 'EXTRA'])
        ->and($full->mutations)->toBe([])->and($full->conflicts)->toBe(['codex']);
});

it('adopts a Codex instance only when the provider it selects is the router, not one it defines and does not select', function () use ($codex): void {
    $personal = ['driver' => 'codex', 'enabled' => true, 'config' => ['launchArgs' => ['-c', 'model_providers.orbit.base_url="'.RouterOrigin.'/v1"',
        '-c', 'model_provider="mine"', '-c', 'model_providers.mine.base_url="https://other.example/v1"']]];

    $plan = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $personal], [], 'key-1');

    expect(array_column($plan->mutations, 'instanceId'))->toBe(['codex_orbit']);
});

it('keeps the own settings a user added to an owned instance through the second pass, a key rotation and a disable, and leaves one with a secret of its own alone', function () use ($codex): void {
    $handMade = ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Router', 'environment' => [['name' => 'EXTRA', 'value' => '1']],
        'config' => ['launchArgs' => ['-c', 'openai_base_url="'.RouterOrigin.'/v1"']]];
    // What Conn holds after a write: the sensitive value is kept out of its client view.
    $held = static function (array $instance): array {
        $instance['environment'] = array_map(static fn (array $variable): array => ($variable['sensitive'] ?? false) ? array_diff_key($variable, ['value' => true]) : $variable, $instance['environment']);

        return $instance;
    };
    $first = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $handMade], ['codex' => 'earlier'], 'key-1');
    $after = ['codex' => $held($first->mutations[0]['instance'])];

    $second = RoutedClientPlan::for(routedProfile(['codex' => $codex]), $after, $first->owned, 'key-1');
    $rotated = RoutedClientPlan::for(routedProfile(['codex' => $codex]), $after, $first->owned, 'key-2');
    $disabled = RoutedClientPlan::for(routedProfile([], ['codex' => [...$codex, 'enabled' => false]]), $after, $first->owned, 'key-1');
    $secret = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => [...$handMade, 'environment' => [['name' => 'MINE', 'sensitive' => true]]]], ['codex' => 'earlier'], 'key-1');

    expect($second->mutations)->toBe([])
        ->and($rotated->mutations[0]['instance']['displayName'])->toBe('Router')
        ->and(array_column($rotated->mutations[0]['instance']['environment'], 'name'))->toBe(['ORBIT_MODEL_KEY', 'EXTRA'])
        ->and([$disabled->mutations[0]['instance']['enabled'], $disabled->mutations[0]['instance']['displayName']])->toBe([false, 'Router'])
        ->and($secret->mutations)->toBe([])->and($secret->conflicts)->toBe(['codex']);
});

it('keeps the managed instance beside a personal one there when the personal instance goes', function () use ($codex): void {
    $plan = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex_orbit' => $codex], ['codex_orbit' => 'old'], 'key-1');

    expect(array_column($plan->mutations, 'instanceId'))->toBe(['codex_orbit'])->and($plan->owned)->not->toHaveKey('codex');
});

it('leaves a Codex instance alone when a later --config selects another provider than an earlier Orbit selection', function () use ($codex): void {
    $personal = ['driver' => 'codex', 'enabled' => true, 'config' => ['launchArgs' => ['-c', 'model_provider="orbit"',
        '-c', 'model_providers.orbit.base_url="'.RouterOrigin.'/v1"', '--config=model_provider="personal"', '-c', 'model_providers.personal.base_url="https://p.example/v1"']]];
    $equals = ['driver' => 'codex', 'enabled' => true, 'config' => ['launchArgs' => ['-c', 'model_provider="orbit"',
        '-c', 'model_providers.orbit.base_url="'.RouterOrigin.'/v1"', '-c=model_provider="personal"']]];

    expect(array_column(RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $personal], [], 'key-1')->mutations, 'instanceId'))->toBe(['codex_orbit'])
        ->and(array_column(RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $equals], [], 'key-1')->mutations, 'instanceId'))->toBe(['codex_orbit']);
});

it('keeps the non-routing launch arguments a user added to an owned Codex instance through a repair, the second pass, rotation and disable', function () use ($codex): void {
    $handMade = ['driver' => 'codex', 'enabled' => true, 'config' => ['launchArgs' => ['-c', 'openai_base_url="'.RouterOrigin.'/v1"', '-c', 'model_reasoning_effort="high"']]];
    $first = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $handMade], ['codex' => 'earlier'], 'key-1');
    $payload = $first->mutations[0]['instance'];
    $held = [...$payload, 'environment' => array_map(static fn (array $variable): array => array_diff_key($variable, ['value' => true]), $payload['environment'])];

    $second = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $held], $first->owned, 'key-1');
    $rotated = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $held], $first->owned, 'key-2');
    $disabled = RoutedClientPlan::for(routedProfile([], ['codex' => [...$codex, 'enabled' => false]]), ['codex' => $held], $first->owned, 'key-1');

    expect($payload['config']['launchArgs'])->toContain('model_reasoning_effort="high"')->not->toContain('openai_base_url="'.RouterOrigin.'/v1"')
        ->and($second->mutations)->toBe([])
        ->and($rotated->mutations[0]['instance']['config']['launchArgs'])->toContain('model_reasoning_effort="high"')
        ->and($disabled->mutations[0]['instance']['config']['launchArgs'])->toContain('model_reasoning_effort="high"');
});

it('keeps a Codex setting of the Orbit provider that the mapping does not set on an owned instance, through a repair, rotation and disable', function () use ($codex): void {
    $handMade = ['driver' => 'codex', 'enabled' => true, 'config' => ['launchArgs' => ['-c', 'model_provider="orbit"',
        '-c', 'model_providers.orbit.base_url="'.RouterOrigin.'/v1"', '-c', 'model_providers.orbit.request_max_retries=6']]];
    $first = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $handMade], ['codex' => 'earlier'], 'key-1');
    $payload = $first->mutations[0]['instance'];
    $held = [...$payload, 'environment' => array_map(static fn (array $variable): array => array_diff_key($variable, ['value' => true]), $payload['environment'])];
    $rotated = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $held], $first->owned, 'key-2');
    $disabled = RoutedClientPlan::for(routedProfile([], ['codex' => [...$codex, 'enabled' => false]]), ['codex' => $held], $first->owned, 'key-1');

    expect($payload['config']['launchArgs'])->toContain('model_providers.orbit.request_max_retries=6')
        ->and($rotated->mutations[0]['instance']['config']['launchArgs'])->toContain('model_providers.orbit.request_max_retries=6')
        ->and($disabled->mutations[0]['instance']['config']['launchArgs'])->toContain('model_providers.orbit.request_max_retries=6');
});

it('rewrites an owned Codex instance that holds its launch arguments as a list, which Conn ignores, once as the string, keeping the user\'s arguments', function () use ($codex, $view): void {
    $list = [...CodexLaunchArgs::split($codex['config']['launchArgs']), '-c', 'model_reasoning_effort="high"'];
    $personal = ['driver' => 'codex', 'enabled' => true, 'displayName' => 'Mine', 'config' => ['model' => 'gpt-personal']];
    // The Orbit-owned instance at `codex`, and at `codex_orbit` beside a user's own `codex`, each with the current digest.
    foreach (['codex' => [], 'codex_orbit' => ['codex' => $personal]] as $target => $others) {
        $held = [...$view($codex), 'config' => [...$codex['config'], 'launchArgs' => $list]];
        $first = RoutedClientPlan::for(routedProfile(['codex' => $codex]), [...$others, $target => $held], [$target => routedDigest($codex)], 'key-1');
        $written = $first->mutations[0]['instance'] ?? [];
        $second = RoutedClientPlan::for(routedProfile(['codex' => $codex]), [...$others, $target => $view($written)], $first->owned, 'key-1');

        expect(array_column($first->mutations, 'instanceId'))->toBe([$target])
            ->and($written['config']['launchArgs'])->toBe($codex['config']['launchArgs'].' -c \'model_reasoning_effort="high"\'')
            ->and($second->mutations)->toBe([]);
    }
});

it('repairs an owned Codex instance whose appended override selects another provider', function () use ($codex): void {
    $first = RoutedClientPlan::for(routedProfile(['codex' => $codex]), [], [], 'key-1');
    $held = [...$codex, 'environment' => [['name' => 'ORBIT_MODEL_KEY', 'sensitive' => true]],
        'config' => [...$codex['config'], 'launchArgs' => $codex['config']['launchArgs'].' \'--config=model_provider="openai"\'']];

    $plan = RoutedClientPlan::for(routedProfile(['codex' => $codex]), ['codex' => $held], $first->owned, 'key-1');

    expect(array_column($plan->mutations, 'instanceId'))->toBe(['codex'])
        ->and($plan->mutations[0]['instance']['config']['launchArgs'])->not->toContain('--config=model_provider="openai"');
});

it('never adopts an unowned instance, even a disabled one that routes through the router, and applies the managed one beside it', function (): void {
    $claude = ['driver' => 'claudeAgent', 'enabled' => true, 'environment' => [['name' => 'ANTHROPIC_BASE_URL', 'value' => RouterOrigin],
        ['name' => 'ANTHROPIC_AUTH_TOKEN', 'value' => '#orbit-model-key', 'sensitive' => true]], 'config' => ['binaryPath' => '/opt/orbit/vite-plus/bin/claude']];
    $userMade = ['driver' => 'claudeAgent', 'enabled' => false, 'environment' => [['name' => 'ANTHROPIC_BASE_URL', 'value' => RouterOrigin]],
        'config' => ['binaryPath' => '/home/nick/bin/claude']];

    $plan = RoutedClientPlan::for(routedProfile(['claudeAgent' => $claude]), ['claudeAgent' => $userMade], [], 'key-1');
    $full = RoutedClientPlan::for(routedProfile(['claudeAgent' => $claude]), ['claudeAgent' => $userMade, 'claudeAgent_orbit' => $userMade], [], 'key-1');

    expect(array_column($plan->mutations, 'instanceId'))->toBe(['claudeAgent_orbit'])
        ->and($plan->owned)->toHaveKey('claudeAgent_orbit')->not->toHaveKey('claudeAgent')
        ->and($full->mutations)->toBe([])->and($full->conflicts)->toBe(['claudeAgent']);
});
