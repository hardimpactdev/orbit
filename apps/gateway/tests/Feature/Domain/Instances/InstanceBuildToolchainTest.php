<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceImage;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Process;

const BUILD_TOOLCHAIN_SCRIPT = __DIR__.'/../../../../../../bin/install-build-toolchain';

/**
 * Run the script with a `dpkg` that answers `$installed` and a `sudo` that records its arguments, both first in PATH.
 *
 * @return array{exit: int, sudo: list<string>, dpkg: string}
 */
function runBuildToolchain(bool $installed): array
{
    $folder = sys_get_temp_dir().'/build-toolchain-'.bin2hex(random_bytes(4));
    File::ensureDirectoryExists($folder);
    file_put_contents("{$folder}/dpkg", "#!/bin/sh\necho \"\$*\" > {$folder}/dpkg-args\nexit ".($installed ? 0 : 1)."\n");
    file_put_contents("{$folder}/sudo", "#!/bin/sh\necho \"\$*\" >> {$folder}/sudo-calls\n");
    chmod("{$folder}/dpkg", 0755);
    chmod("{$folder}/sudo", 0755);

    try {
        $result = Process::env(['PATH' => "{$folder}:/usr/bin:/bin"])->run(['sh', BUILD_TOOLCHAIN_SCRIPT]);

        return [
            'exit' => (int) $result->exitCode(),
            'sudo' => is_file("{$folder}/sudo-calls") ? array_values(array_filter(explode("\n", (string) file_get_contents("{$folder}/sudo-calls")))) : [],
            'dpkg' => trim((string) file_get_contents("{$folder}/dpkg-args")),
        ];
    } finally {
        File::deleteDirectory($folder);
    }
}

it('builds the container image with the C toolchain that the pinned Rust links with, and with no pkg-config', function (): void {
    expect(InstanceImage::BuildPackages)->toBe(['gcc', 'libc6-dev', 'binutils'])
        ->and(InstanceImage::Packages)->toContain(...InstanceImage::BuildPackages)
        ->and(InstanceImage::Packages)->not->toContain('pkg-config');
});

it('installs the very packages of the image in a default that runs an older one, holding one list', function (): void {
    $script = (string) file_get_contents(BUILD_TOOLCHAIN_SCRIPT);

    expect($script)->toContain('PACKAGES="'.implode(' ', InstanceImage::BuildPackages).'"')
        ->and(is_executable(BUILD_TOOLCHAIN_SCRIPT))->toBeTrue();
});

it('does nothing in a container that has every build package', function (): void {
    $run = runBuildToolchain(installed: true);

    expect($run['exit'])->toBe(0)
        ->and($run['dpkg'])->toBe('-s '.implode(' ', InstanceImage::BuildPackages))
        ->and($run['sudo'])->toBe([]);
});

it('installs the build packages through sudo, without a prompt, when one is missing', function (): void {
    $run = runBuildToolchain(installed: false);

    expect($run['exit'])->toBe(0)
        ->and($run['sudo'])->toBe([
            '-n apt-get update -qq',
            '-n env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends '.implode(' ', InstanceImage::BuildPackages),
        ]);
});
