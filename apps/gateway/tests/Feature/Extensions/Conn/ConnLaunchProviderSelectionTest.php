<?php

declare(strict_types=1);

use Orbit\Extensions\Conn\Domain\ConnLaunchProviderSelection;

it('uses the requested provider only if the workspace enables it', function (): void {
    $catalog = ['providers' => [
        ['instanceId' => 'codex-custom', 'driver' => 'codex', 'enabled' => true, 'override_enabled' => false, 'status' => 'ready',
            'models' => [['slug' => 'other']]],
        ['instanceId' => 'codex', 'driver' => 'codex', 'enabled' => false, 'override_enabled' => true, 'status' => 'ready',
            'models' => [['slug' => 'custom', 'isDefault' => true, 'isCustom' => true], ['slug' => 'stock', 'isDefault' => true]]],
    ]];

    expect(ConnLaunchProviderSelection::select($catalog, 'codex'))->toBe([
        'requested_provider_available' => true, 'model_selection' => null,
    ])->and(ConnLaunchProviderSelection::select($catalog, 'codex-custom'))->toBe([
        'requested_provider_available' => false, 'model_selection' => ['instanceId' => 'codex', 'model' => 'stock'],
    ]);
});

it('preserves the configured default and falls across provider groups only when needed', function (): void {
    $catalog = ['providers' => [
        ['instanceId' => 'claudeAgent', 'driver' => 'claudeAgent', 'enabled' => true, 'status' => 'error', 'models' => []],
        ['instanceId' => 'codex-custom', 'driver' => 'codex', 'enabled' => true, 'status' => 'ready', 'models' => [['slug' => 'c']]],
        ['instanceId' => 'codex', 'driver' => 'codex', 'enabled' => true, 'status' => 'ready', 'models' => []],
    ]];

    expect(ConnLaunchProviderSelection::select($catalog, null))->toBe([
        'requested_provider_available' => false, 'model_selection' => ['instanceId' => 'codex', 'model' => 'gpt-6-astra'],
    ])->and(ConnLaunchProviderSelection::select([...$catalog, 'defaultModelSelection' => [
        'instanceId' => 'codex-custom', 'model' => 'c', 'options' => ['reasoningEffort' => 'high'],
    ]], null))->toBe([
        'requested_provider_available' => false,
        'model_selection' => ['instanceId' => 'codex-custom', 'model' => 'c', 'options' => ['reasoningEffort' => 'high']],
    ]);
});
