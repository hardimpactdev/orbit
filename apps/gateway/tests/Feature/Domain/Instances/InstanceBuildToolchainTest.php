<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceImage;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Process;

/**
 * Run the program that the runtime folder ships, with a `dpkg-query` that answers the given dpkg status of each package and a `sudo`
 * that records its arguments, both first in PATH. `$healed` is the status each package has after `apt-get install` ran, or null
 * when the install changes nothing. The first `$configureFailures` runs of `dpkg --configure -a` fail, as with an unpacked package
 * that lacks a dependency.
 *
 * @param  array<string, string>  $statuses
 * @return array{exit: int, sudo: list<string>, queried: list<string>}
 */
function runBuildToolchain(array $statuses, ?string $healed = 'install ok installed', int $configureFailures = 0): array
{
    $folder = sys_get_temp_dir().'/build-toolchain-'.bin2hex(random_bytes(4));
    File::ensureDirectoryExists("{$folder}/status");
    foreach ($statuses as $package => $status) {
        file_put_contents("{$folder}/status/{$package}", $status);
    }
    file_put_contents("{$folder}/dpkg-query", "#!/bin/sh\nfor last; do :; done\necho \"\$last\" >> {$folder}/queried\n"
        ."[ -f {$folder}/status/\$last ] && cat {$folder}/status/\$last\n");
    file_put_contents("{$folder}/sudo", "#!/bin/sh\necho \"\$*\" >> {$folder}/sudo-calls\n"
        ."case \"\$*\" in *'dpkg --configure'*) n=\$(cat {$folder}/configures 2>/dev/null || echo 0); n=\$((n + 1)); echo \$n > {$folder}/configures; [ \$n -le {$configureFailures} ] && exit 1;; esac\n"
        .($healed === null ? '' : "case \"\$*\" in *'apt-get install'*) for p in ".implode(' ', InstanceImage::BuildPackages)."; do printf '%s' '{$healed}' > {$folder}/status/\$p; done;; esac\n")
        .'exit 0'."\n");
    file_put_contents("{$folder}/install-build-toolchain", InstanceFolderPlan::buildToolchain());
    foreach (['dpkg-query', 'sudo', 'install-build-toolchain'] as $program) {
        chmod("{$folder}/{$program}", 0755);
    }

    try {
        $result = Process::env(['PATH' => "{$folder}:/usr/bin:/bin"])->run(['sh', "{$folder}/install-build-toolchain"]);
        $lines = static fn (string $name): array => is_file("{$folder}/{$name}") ? array_values(array_filter(explode("\n", (string) file_get_contents("{$folder}/{$name}")))) : [];

        return ['exit' => (int) $result->exitCode(), 'sudo' => $lines('sudo-calls'), 'queried' => $lines('queried')];
    } finally {
        File::deleteDirectory($folder);
    }
}

/** @return array<string, string> Every build package with the one dpkg status. */
function buildPackagesWith(string $status): array
{
    return array_fill_keys(InstanceImage::BuildPackages, $status);
}

const BUILD_TOOLCHAIN_CONFIGURE = '-n env DEBIAN_FRONTEND=noninteractive dpkg --configure -a';
const BUILD_TOOLCHAIN_REPAIR = '-n env DEBIAN_FRONTEND=noninteractive apt-get -f install -y -qq';
const BUILD_TOOLCHAIN_INSTALL = [
    '-n apt-get update -qq',
    BUILD_TOOLCHAIN_CONFIGURE,
    '-n env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends gcc libc6-dev binutils',
];

it('builds the container image with the C toolchain that the pinned Rust links with, and with no pkg-config', function (): void {
    expect(InstanceImage::BuildPackages)->toBe(['gcc', 'libc6-dev', 'binutils'])
        ->and(InstanceImage::Packages)->toContain(...InstanceImage::BuildPackages)
        ->and(InstanceImage::Packages)->not->toContain('pkg-config');
});

it('ships the install program in the development runtime folder only, and a deploy step calls it by its absolute path', function (): void {
    $instances = app(CurrentRecipe::class)->currentRecipe()->instances;
    $development = InstanceFolderPlan::for($instances)['runtime'];
    $production = InstanceFolderPlan::for($instances, production: true)['runtime'];

    expect($development['scripts']['install-build-toolchain'])->toBe(InstanceFolderPlan::buildToolchain())
        ->and($production['scripts'])->not->toHaveKey('install-build-toolchain')
        ->and(InstanceFolderPlan::BuildToolchainPath)->toBe(InstanceHostIntent::RuntimeFolder.'/current/bin/install-build-toolchain')
        // The program lists the image's very packages: one list, read from InstanceImage.
        ->and(InstanceFolderPlan::buildToolchain())->toContain('PACKAGES="'.implode(' ', InstanceImage::BuildPackages).'"');
});

it('does nothing while every build package has the dpkg status install ok installed', function (): void {
    $run = runBuildToolchain(buildPackagesWith('install ok installed'));

    expect($run['exit'])->toBe(0)
        ->and($run['sudo'])->toBe([])
        ->and($run['queried'])->toBe(InstanceImage::BuildPackages);
});

it('installs when a package is missing, only unpacked or half configured, or removed with its configuration', function (string $status): void {
    $run = runBuildToolchain([...buildPackagesWith('install ok installed'), 'libc6-dev' => $status]);

    expect($run['exit'])->toBe(0)
        ->and($run['sudo'])->toBe(BUILD_TOOLCHAIN_INSTALL);
})->with([
    'unpacked, not configured' => 'install ok unpacked',
    'half configured' => 'install ok half-configured',
    'half installed' => 'install ok half-installed',
    'removed, configuration kept' => 'deinstall ok config-files',
    'triggers awaited' => 'install ok triggers-awaited',
]);

it('installs when a package is unknown to dpkg, and finishes an unfinished setup first', function (): void {
    $run = runBuildToolchain(['gcc' => 'install ok installed']);

    expect($run['exit'])->toBe(0)
        ->and($run['sudo'])->toBe(BUILD_TOOLCHAIN_INSTALL);
});

it('fails when the packages are still not installed after the install', function (): void {
    $run = runBuildToolchain(buildPackagesWith('install ok half-configured'), healed: null);

    expect($run['exit'])->toBe(1)
        ->and($run['sudo'])->toBe(BUILD_TOOLCHAIN_INSTALL);
});

it('repairs an unpacked package that lacks a dependency with apt-get -f install, configures again, then installs', function (): void {
    $run = runBuildToolchain(buildPackagesWith('install ok unpacked'), configureFailures: 1);

    expect($run['exit'])->toBe(0)
        ->and($run['sudo'])->toBe([
            '-n apt-get update -qq',
            BUILD_TOOLCHAIN_CONFIGURE,
            BUILD_TOOLCHAIN_REPAIR,
            BUILD_TOOLCHAIN_CONFIGURE,
            BUILD_TOOLCHAIN_INSTALL[2],
        ]);
});

it('stops with the failure when configuring still fails after the repair, and installs nothing', function (): void {
    $run = runBuildToolchain(buildPackagesWith('install ok unpacked'), configureFailures: 2);

    expect($run['exit'])->toBe(1)
        ->and($run['sudo'])->toBe(['-n apt-get update -qq', BUILD_TOOLCHAIN_CONFIGURE, BUILD_TOOLCHAIN_REPAIR, BUILD_TOOLCHAIN_CONFIGURE]);
});
