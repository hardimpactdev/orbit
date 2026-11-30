<?php

declare(strict_types=1);

use App\Domain\RoutedClients\CodexLaunchArgs;

it('splits a launchArgs string as Conn 0.6.3 split it into the arguments of codex app-server', function (): void {
    // Observed on the nested fleet (ORB-6329): Conn appended these arguments for this string, its double quotes removed.
    expect(CodexLaunchArgs::split('-c model_provider="orbit" -c model_providers.orbit.base_url="http://10.253.0.1:8319/v1"'))
        ->toBe(['-c', 'model_provider=orbit', '-c', 'model_providers.orbit.base_url=http://10.253.0.1:8319/v1']);
});

it('joins arguments into one string that splits back into them', function (): void {
    $arguments = ['-c', 'model_provider="orbit"', '-c', 'model_providers.orbit.supports_websockets=false', "it's", 'two words', 'a\\b$c'];

    expect(CodexLaunchArgs::join($arguments))->toBeString()
        ->and(CodexLaunchArgs::split(CodexLaunchArgs::join($arguments)))->toBe($arguments)
        ->and(CodexLaunchArgs::join(['-c', 'model_provider="orbit"']))->toBe('-c \'model_provider="orbit"\'');
});

it('refuses a string with an unclosed quote', function (): void {
    expect(CodexLaunchArgs::split('-c "model_provider=orbit'))->toBeNull()
        ->and(CodexLaunchArgs::split("-c 'x"))->toBeNull();
});
