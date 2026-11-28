<?php

declare(strict_types=1);

use Orbit\Sdk\Responses\Gateway\FleetReleaseAssetResponse;

describe(FleetReleaseAssetResponse::class, function (): void {
    it('accepts two-segment and multi-segment asset platform identifiers', function (string $platform, string $name): void {
        $sha256 = str_repeat('a', 64);
        $url = "https://github.com/hardimpactdev/orbit/releases/download/cli-v0.11021.0/{$name}";

        $asset = FleetReleaseAssetResponse::fromGatewayData([
            'platform' => $platform,
            'name' => $name,
            'url' => $url,
            'sha256' => $sha256,
        ]);

        expect($asset->platform)->toBe($platform)
            ->and($asset->name)->toBe($name)
            ->and($asset->url)->toBe($url)
            ->and($asset->sha256)->toBe($sha256)
            ->and($asset->toArray())->toBe([
                'platform' => $platform,
                'name' => $name,
                'url' => $url,
                'sha256' => $sha256,
            ]);
    })->with([
        'agent linux x86_64' => ['linux-x86_64', 'orbit-agent-linux-x86_64'],
        'cli macos arm64' => ['macos-arm64', 'orbit-0.11021.0-macos-arm64'],
        'executor linux x86_64' => ['executor-linux-x86_64', 'orbit-executor-linux-x86_64'],
        'executor linux arm64' => ['executor-linux-arm64', 'orbit-executor-linux-arm64'],
    ]);

    it('rejects malformed asset platform identifiers', function (mixed $platform): void {
        expect(fn (): FleetReleaseAssetResponse => FleetReleaseAssetResponse::fromGatewayData([
            'platform' => $platform,
            'name' => 'orbit-executor-linux-x86_64',
            'url' => 'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.11021.0/orbit-executor-linux-x86_64',
            'sha256' => str_repeat('a', 64),
        ]))->toThrow(InvalidArgumentException::class, 'A desired fleet state asset is invalid.');
    })->with([
        'single segment' => ['linux'],
        'leading hyphen' => ['-linux-x86_64'],
        'trailing hyphen' => ['executor-linux-x86_64-'],
        'empty segment' => ['executor--linux-x86_64'],
        'uppercase' => ['Executor-linux-x86_64'],
        'underscore in leading segment' => ['executor_bin-linux-x86_64'],
        'trailing newline' => ["executor-linux-x86_64\n"],
        'non-string' => [123],
    ]);
});
