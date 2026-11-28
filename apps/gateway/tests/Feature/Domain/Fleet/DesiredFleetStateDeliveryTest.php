<?php

declare(strict_types=1);

use App\Actions\Gateway\ShowDesiredFleetStateAction;
use App\Data\Fleet\DesiredAgentData;
use App\Data\Fleet\DesiredCliReleaseData;
use App\Data\Fleet\FleetReleaseAssetData;
use App\Domain\Fleet\CliReleaseCatalog;
use App\Domain\Fleet\CliReleaseName;
use App\Domain\Fleet\ReleaseHistory;
use App\Infrastructure\AgentCommands\AgentDelivery;
use Orbit\Sdk\Responses\Gateway\DesiredFleetStateResponse;

it('excludes executor artifacts from DesiredAgentData::fromDelivery() so deployed CLIs parse agent.assets', function (): void {
    $delivery = new AgentDelivery(resource_path('agent/frozen-manifest.json'), '/unused');

    expect($delivery->artifacts())->toHaveKey('executor-linux-x86_64');

    $agent = DesiredAgentData::fromDelivery($delivery);
    $platforms = array_map(static fn (FleetReleaseAssetData $asset): string => $asset->platform, $agent->assets);

    expect($platforms)->toBe(['linux-x86_64', 'macos-aarch64', 'macos-x86_64'])
        ->and($platforms)->not->toContain('executor-linux-x86_64');

    foreach ($platforms as $platform) {
        // Legacy CLIs (<= 0.11026.0) validate every asset platform against this two-segment regex.
        expect(preg_match('/\A[a-z0-9]+-[a-z0-9_]+\z/D', $platform))->toBe(1);
    }
});

it('produces ShowDesiredFleetStateAction output that DesiredFleetStateResponse::fromGatewayData() parses cleanly', function (): void {
    require_once base_path('../../packages/php-sdk/src/Responses/Gateway/FleetReleaseAssetResponse.php');
    require_once base_path('../../packages/php-sdk/src/Responses/Gateway/DesiredCliReleaseResponse.php');
    require_once base_path('../../packages/php-sdk/src/Responses/Gateway/DesiredAgentResponse.php');
    require_once base_path('../../packages/php-sdk/src/Responses/Gateway/DesiredFleetStateResponse.php');

    $commit = str_repeat('a', 40);
    $release = new CliReleaseName(11026);

    config(['cache.default' => 'array', 'app.version' => $commit]);
    app()->instance(AgentDelivery::class, new AgentDelivery(resource_path('agent/frozen-manifest.json'), '/unused'));

    $history = $this->mock(ReleaseHistory::class);
    $history->shouldReceive('commit')->with($commit)->once()->andReturn($commit);
    $history->shouldReceive('count')->with($commit)->once()->andReturn(11026);

    $cli = DesiredCliReleaseData::available(
        $release,
        $commit,
        'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.11026.0/SHA256SUMS',
        [
            new FleetReleaseAssetData(
                platform: 'linux-x86_64',
                name: 'orbit-0.11026.0-linux-x86_64',
                url: 'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.11026.0/orbit-0.11026.0-linux-x86_64',
                sha256: str_repeat('c', 64),
            ),
            new FleetReleaseAssetData(
                platform: 'macos-arm64',
                name: 'orbit-0.11026.0-macos-arm64',
                url: 'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.11026.0/orbit-0.11026.0-macos-arm64',
                sha256: str_repeat('d', 64),
            ),
        ],
    );

    $this->mock(CliReleaseCatalog::class)
        ->shouldReceive('find')
        ->with($commit, Mockery::type(CliReleaseName::class))
        ->once()
        ->andReturn($cli);

    $payload = app(ShowDesiredFleetStateAction::class)->handle()->toArray();
    $parsed = DesiredFleetStateResponse::fromGatewayData($payload, '0198e15c-bf97-7c23-8f1f-61b8fe67a844');

    expect($parsed->toArray())->toBe($payload)
        ->and($parsed->agent->asset('linux-x86_64'))->not->toBeNull()
        ->and($parsed->agent->asset('macos-aarch64'))->not->toBeNull()
        ->and($parsed->agent->asset('macos-x86_64'))->not->toBeNull()
        ->and($parsed->agent->asset('executor-linux-x86_64'))->toBeNull();
});
