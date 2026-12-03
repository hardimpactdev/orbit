<?php

declare(strict_types=1);

use Illuminate\Support\Facades\File;
use Symfony\Component\Process\Process;
use Symfony\Component\Yaml\Yaml;

afterEach(function (): void {
    foreach (cli_release_temp() as $path) {
        File::deleteDirectory($path);
    }

    cli_release_temp(reset: true);
});

/**
 * @return list<string>
 */
function cli_release_temp(?string $prefix = null, bool $reset = false): array|string
{
    static $paths = [];

    if ($reset) {
        $paths = [];

        return $paths;
    }

    if ($prefix === null) {
        return $paths;
    }

    $path = sys_get_temp_dir().'/'.$prefix.'-'.bin2hex(random_bytes(6));
    $paths[] = $path;

    return $path;
}

function cli_release_repo_root(): string
{
    return dirname(base_path(), 2);
}

/**
 * @param  list<string>  $command
 * @return array{int, string, string}
 */
function cli_release_run(array $command, string $cwd): array
{
    $process = new Process($command, $cwd, [
        'GIT_CONFIG_GLOBAL' => '/dev/null',
        'GIT_CONFIG_NOSYSTEM' => '1',
        'GIT_AUTHOR_NAME' => 'Orbit Test',
        'GIT_AUTHOR_EMAIL' => 'test@orbit.invalid',
        'GIT_COMMITTER_NAME' => 'Orbit Test',
        'GIT_COMMITTER_EMAIL' => 'test@orbit.invalid',
    ]);
    $process->run();

    return [(int) $process->getExitCode(), trim($process->getOutput()), trim($process->getErrorOutput())];
}

function cli_release_git(string $repo, string ...$arguments): string
{
    [$exitCode, $stdout, $stderr] = cli_release_run(['git', ...$arguments], $repo);

    expect($exitCode)->toBe(0, $stderr);

    return $stdout;
}

/**
 * A git repository with its own copy of bin/orbit-cli-release-version, so the
 * script counts the fixture's commits instead of the Orbit checkout's.
 */
function cli_release_fixture_repo(): string
{
    $repo = (string) cli_release_temp('orbit-cli-release');
    File::ensureDirectoryExists($repo.'/bin');
    File::copy(cli_release_repo_root().'/bin/orbit-cli-release-version', $repo.'/bin/orbit-cli-release-version');
    chmod($repo.'/bin/orbit-cli-release-version', 0755);

    cli_release_git($repo, 'init', '--quiet', '--initial-branch=main');
    cli_release_git($repo, 'add', 'bin');

    return $repo;
}

function cli_release_commit(string $repo, string $message): string
{
    cli_release_git($repo, 'commit', '--quiet', '--allow-empty', '-m', $message);

    return cli_release_git($repo, 'rev-parse', 'HEAD');
}

/**
 * @return array{int, string, string}
 */
function cli_release_version(string $repo, string ...$arguments): array
{
    return cli_release_run([$repo.'/bin/orbit-cli-release-version', ...$arguments], sys_get_temp_dir());
}

function cli_release_fake_binary(string $path, string $platform): void
{
    $header = match ($platform) {
        'linux-x86_64' => "\x7fELF\x02\x01\x01".str_repeat("\0", 11)."\x3e\x00",
        'linux-aarch64' => "\x7fELF\x02\x01\x01".str_repeat("\0", 11)."\xb7\x00",
        'macos-arm64', 'macos-aarch64' => "\xcf\xfa\xed\xfe\x0c\x00\x00\x01".str_repeat("\0", 12),
        'macos-x86_64' => "\xcf\xfa\xed\xfe\x07\x00\x00\x01".str_repeat("\0", 12),
    };

    File::ensureDirectoryExists(dirname($path));
    File::put($path, $header.str_repeat($platform, 64));
}

function cli_release_artifacts(): string
{
    $root = (string) cli_release_temp('orbit-cli-artifacts');
    cli_release_fake_binary($root.'/artifacts/orbit-linux-x64/linux-x64', 'linux-x86_64');
    cli_release_fake_binary($root.'/artifacts/orbit-macos-arm64/mac-arm', 'macos-arm64');
    $rust = $root.'/artifacts/rust-gateway-linux-x86_64';
    $rustBinary = 'orbit-gateway-rust-0.4681.0-linux-x86_64';
    $rustMetadata = 'rust-gateway-version.json';
    cli_release_fake_binary($rust.'/'.$rustBinary, 'linux-x86_64');
    File::put($rust.'/'.$rustMetadata, json_encode([
        'version' => '0.4681.0', 'commit' => str_repeat('a', 40),
        'target' => 'x86_64-unknown-linux-musl', 'binary' => $rustBinary,
    ], JSON_THROW_ON_ERROR));
    File::put($rust.'/SHA256SUMS', implode('', array_map(
        static fn (string $name): string => hash_file('sha256', $rust.'/'.$name)."  {$name}\n",
        [$rustBinary, $rustMetadata],
    )));
    // CI's tested agent delivery, as tools/combine_agent_delivery.py writes it.
    $manifest = ['commit' => str_repeat('a', 40), 'version' => '0.5.0', 'artifacts' => []];
    foreach (['linux-x86_64', 'macos-aarch64', 'macos-x86_64'] as $platform) {
        cli_release_fake_binary($root.'/agent-delivery/orbit-agent-'.$platform, $platform);
        $manifest['artifacts'][$platform] = ['path' => 'orbit-agent-'.$platform, 'sha256' => hash_file('sha256', $root.'/agent-delivery/orbit-agent-'.$platform)];
    }
    // The executor ships beside the agent, Linux only (ADR 0266).
    cli_release_fake_binary($root.'/agent-delivery/orbit-executor-linux-x86_64', 'linux-x86_64');
    $manifest['artifacts']['executor-linux-x86_64'] = ['path' => 'orbit-executor-linux-x86_64', 'sha256' => hash_file('sha256', $root.'/agent-delivery/orbit-executor-linux-x86_64')];
    File::put($root.'/agent-delivery/manifest.json', json_encode($manifest, JSON_PRETTY_PRINT));

    return $root;
}

/**
 * @return array{int, string, string}
 */
function cli_release_assets(string $root, string $version, bool $agent = false): array
{
    return cli_release_run([
        cli_release_repo_root().'/bin/orbit-cli-release-assets',
        $version,
        $root.'/artifacts',
        $root.'/release',
        ...($agent ? [$root.'/agent-delivery', 'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.4681.0/'] : []),
    ], $root);
}

describe('CLI release version', function (): void {
    it('numbers a commit by the commits it reaches and tags it cli-v0.N.0', function (): void {
        $repo = cli_release_fixture_repo();
        $first = cli_release_commit($repo, 'first');
        cli_release_commit($repo, 'second');
        $third = cli_release_commit($repo, 'third');

        expect(cli_release_version($repo, $first))->toBe([0, '0.1.0', ''])
            ->and(cli_release_version($repo, $third))->toBe([0, '0.3.0', ''])
            ->and(cli_release_version($repo, '--tag', $third))->toBe([0, 'cli-v0.3.0', ''])
            ->and(cli_release_version($repo, 'HEAD~1'))->toBe([0, '0.2.0', '']);
    });

    it('orders a merge commit after every commit it brings onto main', function (): void {
        $repo = cli_release_fixture_repo();
        $base = cli_release_commit($repo, 'base');
        cli_release_git($repo, 'checkout', '--quiet', '-b', 'feature');
        cli_release_commit($repo, 'feature one');
        $feature = cli_release_commit($repo, 'feature two');
        cli_release_git($repo, 'checkout', '--quiet', 'main');
        $mainOnly = cli_release_commit($repo, 'main only');
        cli_release_git($repo, 'merge', '--quiet', '--no-ff', '-m', 'Merge feature', 'feature');
        $merge = cli_release_git($repo, 'rev-parse', 'HEAD');

        $versions = array_map(
            static fn (string $commit): int => (int) explode('.', cli_release_version($repo, $commit)[1])[1],
            [$base, $mainOnly, $feature, $merge],
        );

        expect($versions)->toBe([1, 2, 3, 5]);
    });

    it('releases only commits on the first-parent history of main', function (): void {
        $repo = cli_release_fixture_repo();
        $base = cli_release_commit($repo, 'base');
        cli_release_git($repo, 'checkout', '--quiet', '-b', 'feature');
        $feature = cli_release_commit($repo, 'feature');
        cli_release_git($repo, 'checkout', '--quiet', 'main');
        $mainOnly = cli_release_commit($repo, 'main only');
        cli_release_git($repo, 'merge', '--quiet', '--no-ff', '-m', 'Merge feature', 'feature');
        $merge = cli_release_git($repo, 'rev-parse', 'HEAD');

        expect(cli_release_version($repo, '--on-main', 'main', $base)[0])->toBe(0)
            ->and(cli_release_version($repo, '--on-main', 'main', $mainOnly)[0])->toBe(0)
            ->and(cli_release_version($repo, '--tag', '--on-main', 'main', $merge))->toBe([0, 'cli-v0.4.0', ''])
            ->and(cli_release_version($repo, '--on-main', 'main', $feature)[0])->toBe(1)
            ->and(cli_release_version($repo, '--on-main', 'main', $feature)[2])->toContain('first-parent history');
    });

    it('refuses a shallow clone because its count is wrong', function (): void {
        $repo = cli_release_fixture_repo();
        cli_release_commit($repo, 'first');
        cli_release_commit($repo, 'second');
        $shallow = (string) cli_release_temp('orbit-cli-release-shallow');
        cli_release_git(sys_get_temp_dir(), 'clone', '--quiet', '--depth=1', 'file://'.$repo, $shallow);

        [$exitCode, $stdout, $stderr] = cli_release_version($shallow, 'HEAD');

        expect($exitCode)->toBe(1)
            ->and($stdout)->toBe('')
            ->and($stderr)->toContain('shallow clone');
    });

    it('refuses an unknown commit and prints usage without one', function (): void {
        $repo = cli_release_fixture_repo();
        cli_release_commit($repo, 'first');

        [$unknownExit, , $unknownError] = cli_release_version($repo, str_repeat('0', 40));
        [$usageExit, , $usageError] = cli_release_version($repo);

        expect($unknownExit)->toBe(1)
            ->and($unknownError)->toContain('unknown commit')
            ->and($usageExit)->toBe(2)
            ->and($usageError)->toContain('Usage:');
    });
});

describe('CLI release assets', function (): void {
    it('publishes the CLI and Rust Gateway with sorted SHA256SUMS', function (): void {
        $root = cli_release_artifacts();

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        $names = [
            'orbit-0.4681.0-linux-x86_64',
            'orbit-0.4681.0-macos-arm64',
            'orbit-gateway-rust-0.4681.0-linux-x86_64',
            'rust-gateway-version.json',
        ];
        $expectedSums = implode('', array_map(
            static fn (string $name): string => hash_file('sha256', $root.'/release/'.$name)."  {$name}\n",
            $names,
        ));
        $files = array_map(basename(...), File::files($root.'/release'));
        sort($files);

        expect($exitCode)->toBe(0, $stderr)
            ->and($files)->toBe(['SHA256SUMS', ...$names])
            ->and(File::get($root.'/release/SHA256SUMS'))->toBe($expectedSums)
            ->and(File::get($root.'/release/orbit-0.4681.0-macos-arm64'))->toBe(File::get($root.'/artifacts/orbit-macos-arm64/mac-arm'))
            ->and(fileperms($root.'/release/orbit-0.4681.0-linux-x86_64') & 0777)->toBe(0755);
    });

    it('publishes the CLI and Rust Gateway independently of missing or changed agent artifacts', function (string $fault): void {
        $root = cli_release_artifacts();
        match ($fault) {
            'digest' => File::append($root.'/agent-delivery/orbit-agent-linux-x86_64', 'changed'),
            'platform' => cli_release_fake_binary($root.'/agent-delivery/orbit-agent-macos-x86_64', 'macos-aarch64'),
            'missing' => File::delete($root.'/agent-delivery/orbit-agent-macos-aarch64'),
        };

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        expect($exitCode)->toBe(0, $stderr)
            ->and($root.'/release/manifest.json')->not->toBeFile()
            ->and(glob($root.'/release/orbit-agent-*'))->toBe([]);
    })->with(['digest', 'platform', 'missing']);

    it('adds the agent delivery with release URLs when the release carries one', function (): void {
        $root = cli_release_artifacts();

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0', agent: true);

        $agents = ['orbit-agent-linux-x86_64', 'orbit-agent-macos-aarch64', 'orbit-agent-macos-x86_64', 'orbit-executor-linux-x86_64'];
        $checksummed = [...$agents, 'orbit-0.4681.0-linux-x86_64', 'orbit-0.4681.0-macos-arm64',
            'orbit-gateway-rust-0.4681.0-linux-x86_64', 'rust-gateway-version.json'];
        sort($checksummed);
        $files = array_map(basename(...), File::files($root.'/release'));
        sort($files);
        $manifest = json_decode(File::get($root.'/release/manifest.json'), true);

        expect($exitCode)->toBe(0, $stderr)
            ->and($files)->toBe(['SHA256SUMS', 'manifest.json', ...$checksummed])
            ->and(File::get($root.'/release/SHA256SUMS'))->toBe(implode('', array_map(
                static fn (string $name): string => hash_file('sha256', $root.'/release/'.$name)."  {$name}\n",
                $checksummed,
            )))
            ->and($manifest['commit'])->toBe(str_repeat('a', 40))
            ->and($manifest['artifacts']['macos-aarch64'])->toBe([
                'path' => 'orbit-agent-macos-aarch64',
                'sha256' => hash_file('sha256', $root.'/agent-delivery/orbit-agent-macos-aarch64'),
                'url' => 'https://github.com/hardimpactdev/orbit/releases/download/cli-v0.4681.0/orbit-agent-macos-aarch64',
            ])
            ->and($manifest['artifacts']['executor-linux-x86_64']['url'])
            ->toBe('https://github.com/hardimpactdev/orbit/releases/download/cli-v0.4681.0/orbit-executor-linux-x86_64')
            ->and(fileperms($root.'/release/orbit-agent-linux-x86_64') & 0777)->toBe(0755);
    });

    it('refuses an agent delivery whose binaries do not match its manifest', function (string $fault, string $error): void {
        $root = cli_release_artifacts();
        match ($fault) {
            'digest' => File::append($root.'/agent-delivery/orbit-agent-linux-x86_64', 'changed'),
            'platform' => cli_release_fake_binary($root.'/agent-delivery/orbit-agent-macos-x86_64', 'macos-aarch64'),
            'missing' => File::delete($root.'/agent-delivery/orbit-agent-macos-aarch64'),
        };

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0', agent: true);

        expect($exitCode)->toBe(1)
            ->and($stderr)->toContain($error)
            ->and($root.'/release')->not->toBeDirectory();
    })->with([
        ['digest', 'does not match its manifest digest'],
        ['platform', 'is not a macos-x86_64 executable'],
        ['missing', 'missing binary'],
    ]);

    it('refuses a binary built for another platform', function (): void {
        $root = cli_release_artifacts();
        cli_release_fake_binary($root.'/artifacts/orbit-linux-x64/linux-x64', 'linux-aarch64');

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        expect($exitCode)->toBe(1)
            ->and($stderr)->toContain('is not a linux-x86_64 executable')
            ->and($root.'/release')->not->toBeDirectory();
    });

    it('ignores platform entries in an unrelated agent delivery', function (): void {
        $root = cli_release_artifacts();
        cli_release_fake_binary($root.'/agent-delivery/orbit-agent-linux-aarch64', 'linux-aarch64');
        $manifest = json_decode(File::get($root.'/agent-delivery/manifest.json'), true);
        $manifest['artifacts']['linux-aarch64'] = ['path' => 'orbit-agent-linux-aarch64', 'sha256' => hash_file('sha256', $root.'/agent-delivery/orbit-agent-linux-aarch64')];
        ksort($manifest['artifacts']);
        File::put($root.'/agent-delivery/manifest.json', json_encode($manifest));

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        expect($exitCode)->toBe(0, $stderr)
            ->and(glob($root.'/release/orbit-agent-*'))->toBe([]);
    });

    it('refuses a missing binary', function (): void {
        $root = cli_release_artifacts();
        File::delete($root.'/artifacts/orbit-macos-arm64/mac-arm');

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        expect($exitCode)->toBe(1)
            ->and($stderr)->toContain('missing binary')
            ->and($root.'/release')->not->toBeDirectory();
    });

    it('refuses a version that is not a release version', function (string $version): void {
        $root = cli_release_artifacts();

        [$exitCode, , $stderr] = cli_release_assets($root, $version);

        expect($exitCode)->toBe(1)
            ->and($stderr)->toContain('not a release version');
    })->with(['agent-v0.3.0-12-g1a2b3c4', '0.0.0', '1.2.3', 'cli-v0.4681.0', '0.4681.0+dirty']);

    it('refuses to write into an existing output directory', function (): void {
        $root = cli_release_artifacts();
        File::ensureDirectoryExists($root.'/release');

        [$exitCode, , $stderr] = cli_release_assets($root, '0.4681.0');

        expect($exitCode)->toBe(1)
            ->and($stderr)->toContain('output directory already exists');
    });
});

/**
 * @return array<string, mixed>
 */
function cli_release_workflow(): array
{
    $workflow = Yaml::parseFile(cli_release_repo_root().'/.github/workflows/orbit-cli-release.yml');
    expect($workflow)->toBeArray();

    /** @var array<string, mixed> $workflow */
    return $workflow;
}

describe('CLI release workflow', function (): void {
    it('publishes only verified main delivery commits through the shared builder', function (): void {
        $workflow = (string) file_get_contents(cli_release_repo_root().'/.github/workflows/orbit-cli-release.yml');

        expect($workflow)->not->toContain('check_name=Required%20checks')
            ->and($workflow)->toContain('python3 bin/ci-delivery verify --sha "$COMMIT"')
            ->and($workflow)->toContain('fetch-depth: 0')
            ->and($workflow)->toContain('bin/orbit-cli-release-version --on-main origin/main "$REQUESTED_COMMIT"')
            ->and($workflow)->toContain('bin/orbit-cli-release-version --tag --on-main origin/main "$REQUESTED_COMMIT"')
            ->and($workflow)->toContain('uses: ./.github/workflows/orbit-cli-binary.yml')
            ->and($workflow)->toContain('bin/orbit-cli-release-assets "$VERSION" artifacts release')
            ->and($workflow)->toContain('--latest=false')
            ->and($workflow)->toContain('Published releases are never replaced.')
            ->and(substr_count($workflow, 'contents: write'))->toBe(1)
            ->and($workflow)->toContain('cancel-in-progress: false');
    });

    it('admits only main dispatches and verifies exact delivery before building', function (): void {
        $workflow = cli_release_workflow();

        expect(array_keys($workflow['on']))->toBe(['workflow_dispatch'])
            ->and($workflow['on']['workflow_dispatch']['inputs']['commit'])->toMatchArray(['required' => true, 'type' => 'string'])
            ->and($workflow['jobs']['resolve']['if'])->toBe("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'")
            ->and($workflow['concurrency']['group'])->toBe('orbit-cli-release-${{ inputs.commit }}');

        $release = collect($workflow['jobs']['resolve']['steps'])->firstWhere('id', 'release');
        expect($release['env']['REQUESTED_COMMIT'])->toBe('${{ inputs.commit }}');

        $verification = collect($workflow['jobs']['resolve']['steps'])->firstWhere(
            'name', 'Require exact main delivery evidence',
        );
        expect($verification['run'])->toBe('python3 bin/ci-delivery verify --sha "$COMMIT" --release --github-output "$GITHUB_OUTPUT"')
            ->and($verification['env']['COMMIT'])->toBe('${{ steps.release.outputs.commit }}')
            ->and($verification['env'])->not->toHaveKey('SOURCE_RUN_ID')
            ->and($verification)->not->toHaveKey('if')
            ->and($workflow['jobs']['build']['needs'])->toBe('resolve')
            ->and($workflow['jobs']['publish']['needs'])->toBe(['resolve', 'build', 'agent-linux', 'agent-macos']);
    });

    it('names the refusal when GitHub refuses the tag of a commit whose workflows differ from main', function (int $ghExit, string $ghError, bool $workflowsDiffer, bool $named): void {
        $origin = (string) cli_release_temp('orbit-cli-release-origin');
        File::ensureDirectoryExists($origin.'/.github/workflows');
        File::put($origin.'/.github/workflows/ci.yml', "name: CI\n");
        cli_release_git($origin, 'init', '--quiet', '--initial-branch=main');
        // GitHub serves any commit by SHA; a local origin needs this to do the same.
        cli_release_git($origin, 'config', 'uploadpack.allowAnySHA1InWant', 'true');
        cli_release_git($origin, 'add', '.');
        $release = cli_release_commit($origin, 'release commit');

        if ($workflowsDiffer) {
            File::put($origin.'/.github/workflows/ci.yml', "name: CI\non: push\n");
            cli_release_git($origin, 'add', '.');
        }

        cli_release_commit($origin, 'main moved on');
        $checkout = (string) cli_release_temp('orbit-cli-release-checkout');
        cli_release_git(sys_get_temp_dir(), 'clone', '--quiet', '--depth=1', 'file://'.$origin, $checkout);
        $bin = (string) cli_release_temp('orbit-cli-release-bin');
        File::ensureDirectoryExists($bin);
        File::put($bin.'/gh', "#!/bin/sh\necho '{$ghError}' >&2\nexit {$ghExit}\n");
        chmod($bin.'/gh', 0755);

        $steps = array_column(cli_release_workflow()['jobs']['publish']['steps'], null, 'name');
        $process = new Process(['bash', '-e', '-c', $steps['Publish GitHub release']['run']], $checkout, [
            'PATH' => $bin.':'.getenv('PATH'),
            'GIT_CONFIG_GLOBAL' => '/dev/null',
            'GIT_CONFIG_NOSYSTEM' => '1',
            'REPOSITORY' => 'hardimpactdev/orbit',
            'COMMIT' => $release,
            'VERSION' => '0.2.0',
            'TAG' => 'cli-v0.2.0',
        ]);
        $process->run();

        expect($process->getExitCode())->toBe($ghExit === 0 ? 0 : 1)
            ->and($process->getErrorOutput())->toContain($ghError);

        if ($named) {
            expect($process->getOutput())->toContain('::error title=Release refused for a non-tip commit::', $release, 'cli-binaries#commits-without-a-release');
        } else {
            expect($process->getOutput())->not->toContain('::error');
        }
    })->with([
        'workflows differ from main' => [1, 'HTTP 403: Resource not accessible by integration (https://api.github.com/repos/hardimpactdev/orbit/releases)', true, true],
        'same workflows as main' => [1, 'HTTP 403: Resource not accessible by integration (https://api.github.com/repos/hardimpactdev/orbit/releases)', false, false],
        'another failure' => [1, 'HTTP 500 (https://api.github.com/repos/hardimpactdev/orbit/releases)', true, false],
        'secondary rate limit' => [1, 'HTTP 403: You have exceeded a secondary rate limit (https://api.github.com/repos/hardimpactdev/orbit/releases)', true, false],
        'published' => [0, 'Uploading assets', true, false],
    ]);

    it('still explains a refusal when it cannot fetch main to compare the workflows', function (): void {
        $checkout = (string) cli_release_temp('orbit-cli-release-checkout');
        File::ensureDirectoryExists($checkout);
        cli_release_git($checkout, 'init', '--quiet', '--initial-branch=main');
        cli_release_git($checkout, 'remote', 'add', 'origin', 'file://'.$checkout.'-missing');
        $bin = (string) cli_release_temp('orbit-cli-release-bin');
        File::ensureDirectoryExists($bin);
        File::put($bin.'/gh', "#!/bin/sh\necho 'HTTP 403: Resource not accessible by integration' >&2\nexit 1\n");
        chmod($bin.'/gh', 0755);

        $steps = array_column(cli_release_workflow()['jobs']['publish']['steps'], null, 'name');
        $process = new Process(['bash', '-e', '-c', $steps['Publish GitHub release']['run']], $checkout, [
            'PATH' => $bin.':'.getenv('PATH'),
            'GIT_CONFIG_GLOBAL' => '/dev/null',
            'GIT_CONFIG_NOSYSTEM' => '1',
            'REPOSITORY' => 'hardimpactdev/orbit',
            'COMMIT' => str_repeat('a', 40),
            'VERSION' => '0.2.0',
            'TAG' => 'cli-v0.2.0',
        ]);
        $process->run();

        expect($process->getExitCode())->toBe(1)
            ->and($process->getOutput())->toContain('::error title=Release refused::', 'could not be compared');
    });

    it('never runs release-commit code with the write token', function (): void {
        $jobs = cli_release_workflow()['jobs'];

        expect($jobs['publish']['permissions'])->toBe(['contents' => 'write', 'actions' => 'read', 'id-token' => 'write', 'attestations' => 'write'])
            ->and($jobs['publish']['steps'][0]['uses'])->toStartWith('actions/checkout@')
            ->and($jobs['publish']['steps'][0])->toMatchArray([
                'name' => 'Check out the release scripts',
                'with' => ['persist-credentials' => false],
            ])
            ->and($jobs['build'])->not->toHaveKey('permissions')
            ->and(cli_release_workflow()['permissions'])->toBe(['contents' => 'read'])
            ->and($jobs['resolve']['permissions'])->toBe(['contents' => 'read', 'checks' => 'read', 'actions' => 'read']);
    });

    it('names the missing provenance bundle when the release of the commit exists without it', function (bool $withBundle, int $exitCode, string $output): void {
        $bin = (string) cli_release_temp('orbit-cli-release-bin');
        File::ensureDirectoryExists($bin);
        $names = ['SHA256SUMS', 'orbit-0.2.0-linux-x86_64', 'orbit-0.2.0-macos-arm64', 'orbit-gateway-rust-0.2.0-linux-x86_64', 'rust-gateway-version.json', ...($withBundle ? ['provenance.sigstore.json'] : [])];
        File::put($bin.'/release.json', json_encode(['assets' => array_map(static fn (string $name): array => ['name' => $name], $names)]));
        File::put($bin.'/gh', "#!/bin/sh\ncase \"\$2\" in\n  */releases/tags/*) cat '{$bin}/release.json' ;;\n  *) echo \"\$COMMIT\" ;;\nesac\n");
        chmod($bin.'/gh', 0755);
        File::put($bin.'/output', '');

        $steps = array_column(cli_release_workflow()['jobs']['resolve']['steps'], null, 'name');
        $process = new Process(['bash', '-e', '-c', $steps['Check for an existing release']['run']], $bin, [
            'PATH' => $bin.':'.getenv('PATH'),
            'GITHUB_OUTPUT' => $bin.'/output',
            'REPOSITORY' => 'hardimpactdev/orbit',
            'COMMIT' => str_repeat('a', 40),
            'VERSION' => '0.2.0',
            'TAG' => 'cli-v0.2.0',
            'AGENT' => 'false',
        ]);
        $process->run();

        expect($process->getExitCode())->toBe($exitCode)
            ->and($process->getOutput())->toContain($output);
    })->with([
        'a release from before provenance' => [false, 1, 'has no provenance.sigstore.json'],
        'a complete release' => [true, 0, 'is already published'],
    ]);

    it('expects the agent assets only in a release that carries the agent delivery', function (bool $agent, bool $withAgentAssets, int $exitCode): void {
        $bin = (string) cli_release_temp('orbit-cli-release-bin');
        File::ensureDirectoryExists($bin);
        $names = ['SHA256SUMS', 'provenance.sigstore.json', 'orbit-0.2.0-linux-x86_64', 'orbit-0.2.0-macos-arm64', 'orbit-gateway-rust-0.2.0-linux-x86_64', 'rust-gateway-version.json'];
        if ($withAgentAssets) {
            $names = [...$names, 'manifest.json', 'orbit-agent-linux-x86_64', 'orbit-agent-macos-aarch64', 'orbit-agent-macos-x86_64', 'orbit-executor-linux-x86_64'];
        }
        File::put($bin.'/release.json', json_encode(['assets' => array_map(static fn (string $name): array => ['name' => $name], $names)]));
        File::put($bin.'/gh', "#!/bin/sh\ncase \"\$2\" in\n  */releases/tags/*) cat '{$bin}/release.json' ;;\n  *) echo \"\$COMMIT\" ;;\nesac\n");
        chmod($bin.'/gh', 0755);
        File::put($bin.'/output', '');

        $steps = array_column(cli_release_workflow()['jobs']['resolve']['steps'], null, 'name');
        $process = new Process(['bash', '-e', '-c', $steps['Check for an existing release']['run']], $bin, [
            'PATH' => $bin.':'.getenv('PATH'),
            'GITHUB_OUTPUT' => $bin.'/output',
            'REPOSITORY' => 'hardimpactdev/orbit',
            'COMMIT' => str_repeat('a', 40),
            'VERSION' => '0.2.0',
            'TAG' => 'cli-v0.2.0',
            'AGENT' => $agent ? 'true' : 'false',
        ]);
        $process->run();

        expect($process->getExitCode())->toBe($exitCode, $process->getOutput());
    })->with([
        'an agent release with its delivery' => [true, true, 0],
        'an agent release without its delivery' => [true, false, 1],
        'a CLI release with agent assets' => [false, true, 1],
    ]);

    it('builds the agent when its source changed since the previous release, even when that change had no release', function (bool $agentChange, bool $released, string $build): void {
        $repo = cli_release_fixture_repo();
        File::ensureDirectoryExists($repo.'/apps/agent/scripts');
        File::copy(cli_release_repo_root().'/apps/agent/scripts/source-commit', $repo.'/apps/agent/scripts/source-commit');
        chmod($repo.'/apps/agent/scripts/source-commit', 0755);
        File::put($repo.'/apps/agent/source-paths.json', '["apps/agent/src"]');
        File::ensureDirectoryExists($repo.'/apps/agent/src');
        File::ensureDirectoryExists($repo.'/apps/agent/src');
        File::put($repo.'/apps/agent/src/main.rs', 'fn main() {}');
        cli_release_git($repo, 'add', '.');
        cli_release_git($repo, 'tag', 'cli-v0.1.0', cli_release_commit($repo, 'released'));
        File::put($repo.'/apps/agent/src/main.rs', $agentChange ? 'fn main() { 1; }' : 'fn main() {}');
        File::put($repo.'/README.md', 'unreleased');
        cli_release_git($repo, 'add', '.');
        $unreleased = cli_release_commit($repo, 'unreleased change');
        if ($released) {
            cli_release_git($repo, 'tag', 'cli-v0.2.0', $unreleased);
        }
        File::put($repo.'/README.md', 'tip');
        cli_release_git($repo, 'add', '.');
        $tip = cli_release_commit($repo, 'tip');
        File::put($repo.'/output', '');

        $steps = array_column(cli_release_workflow()['jobs']['resolve']['steps'], null, 'name');
        $process = new Process(['bash', '-e', '-c', $steps['Decide whether this release carries an agent delivery']['run']], $repo, [
            'GITHUB_OUTPUT' => $repo.'/output',
            'COMMIT' => $tip,
        ]);
        $process->run();

        expect($process->getExitCode())->toBe(0, $process->getErrorOutput())
            ->and(File::get($repo.'/output'))->toContain("build={$build}\n");
    })->with([
        'an unreleased agent change' => [true, false, 'true'],
        'an agent change already released' => [true, true, 'false'],
        'no agent change' => [false, false, 'false'],
    ]);

    it('builds the agent with a read-only token and names its source commit', function (): void {
        $jobs = cli_release_workflow()['jobs'];

        expect($jobs['resolve']['outputs']['agent'])->toBe('${{ steps.agent.outputs.build }}')
            ->and($jobs['agent-linux']['env'])->toBe(['SOURCE' => '${{ needs.resolve.outputs.agent_source }}'])
            ->and($jobs['agent-linux'])->not->toHaveKey('permissions')
            ->and($jobs['agent-macos'])->not->toHaveKey('permissions')
            ->and($jobs['agent-linux']['if'])->toBe("needs.resolve.outputs.publish == 'true' && needs.resolve.outputs.agent == 'true'")
            ->and($jobs['agent-macos']['if'])->toBe($jobs['agent-linux']['if'])
            ->and($jobs['publish']['needs'])->toBe(['resolve', 'build', 'agent-linux', 'agent-macos'])
            ->and(preg_replace('/\s+/', ' ', $jobs['publish']['if']))->toBe(
                "!cancelled() && needs.build.result == 'success' && ( needs.resolve.outputs.agent != 'true' || "
                ."(needs.agent-linux.result == 'success' && needs.agent-macos.result == 'success') )",
            )
            ->and(array_column($jobs['publish']['steps'], 'run', 'name')['Verify and combine the agent parts'])
            ->toBe('python3 tools/combine_agent_delivery.py agent-delivery agent-parts/agent-delivery-linux agent-parts/agent-delivery-macos');
    });

    it('signs every release file with the workflow identity and publishes the bundle with the release', function (): void {
        $jobs = cli_release_workflow()['jobs'];
        $names = array_column($jobs['publish']['steps'], 'name');
        $steps = array_column($jobs['publish']['steps'], null, 'name');
        $order = static fn (string $name): int => (int) array_search($name, $names, true);

        expect($steps['Attest the release files'])->toBe([
            'name' => 'Attest the release files',
            'id' => 'attest',
            'uses' => 'actions/attest-build-provenance@4d101475d8b20a2381f78447822ac1eab6504dd8',
            'with' => ['subject-path' => 'release/*'],
        ])
            ->and($steps['Add the provenance bundle']['env'])->toBe(['BUNDLE' => '${{ steps.attest.outputs.bundle-path }}'])
            ->and($steps['Add the provenance bundle']['run'])->toBe('install -m 0644 "$BUNDLE" release/provenance.sigstore.json')
            // The subjects are the three prepared CLI files, and the bundle joins them before the one release create.
            ->and($order('Prepare release assets'))->toBeLessThan($order('Attest the release files'))
            ->and($order('Attest the release files'))->toBeLessThan($order('Add the provenance bundle'))
            ->and($order('Add the provenance bundle'))->toBeLessThan($order('Publish GitHub release'))
            ->and($steps['Publish GitHub release']['run'])->toContain('gh release create "$TAG" release/*')
            ->and($steps['Verify the published release']['run'])->toContain('cmp verify/provenance.sigstore.json release/provenance.sigstore.json')
            ->and(array_column($jobs['resolve']['steps'], 'run', 'name')['Check for an existing release'])->toContain('SHA256SUMS provenance.sigstore.json');
    });
});

/**
 * @return array<string, mixed>
 */
function cli_binary_workflow(): array
{
    $workflow = Yaml::parseFile(cli_release_repo_root().'/.github/workflows/orbit-cli-binary.yml');
    expect($workflow)->toBeArray();

    /** @var array<string, mixed> $workflow */
    return $workflow;
}

/**
 * @param  array<string, mixed>  $job
 * @return list<string>
 */
function cli_binary_step_uses(array $job): array
{
    return array_values(array_filter(array_map(
        static fn (array $step): ?string => isset($step['uses']) ? explode('@', $step['uses'])[0] : null,
        $job['steps'],
    )));
}

describe('CLI binary workflow', function (): void {
    it('builds CLI binaries through the parent CI for selected pull requests', function (): void {
        $workflow = cli_binary_workflow();
        $ci = Yaml::parseFile(cli_release_repo_root().'/.github/workflows/ci.yml');
        expect($workflow['on'])->not->toHaveKey('pull_request')
            ->and($workflow['on']['workflow_call']['inputs']['commit']['required'])->toBeTrue()
            ->and($ci['on'])->toHaveKey('pull_request')
            ->and($ci['jobs']['cli']['uses'])->toBe('./.github/workflows/orbit-cli-binary.yml');
    });

    it('cancels superseded PR builds without grouping release calls together', function (): void {
        $concurrency = cli_binary_workflow()['concurrency'];

        expect($concurrency)->toBe([
            'group' => 'cli-binary-${{ github.event_name == \'pull_request\' && format(\'pr-{0}\', github.event.pull_request.number) || format(\'run-{0}\', github.run_id) }}',
            'cancel-in-progress' => true,
        ]);
    });

    it('retains PR binaries for seven days and release-transfer binaries for thirty', function (): void {
        $upload = collect(cli_binary_workflow()['jobs']['build']['steps'])->firstWhere('name', 'Upload binary');

        expect($upload['with']['retention-days'])->toBe('${{ github.event_name == \'pull_request\' && 7 || 30 }}');
    });

    it('cross-builds every target with amd64 recipe PHP', function (): void {
        $build = cli_binary_workflow()['jobs']['build'];
        $runners = array_column($build['strategy']['matrix']['include'], 'runner', 'target');

        // PHPacker appends the PHAR to a prebuilt PHP, so a macOS target needs no Mac to build.
        expect($runners)->toBe([
            'linux-x64' => 'ubuntu-26.04',
            'macos-arm64' => 'ubuntu-26.04',
        ])
            ->and($build['outputs'])->toBe(['version' => '${{ steps.version.outputs.value }}']);
    });

    it('builds only supported CLI platforms without running test jobs during migration', function (): void {
        $jobs = cli_binary_workflow()['jobs'];
        expect(array_keys($jobs))->toBe(['build'])
            ->and(array_column($jobs['build']['strategy']['matrix']['include'], 'target'))->toBe(['linux-x64', 'macos-arm64'])
            ->and(collect($jobs['build']['steps'])->firstWhere('name', 'Run the binary on its own platform'))->toBeNull();
    });

    it('sets up the recipe PHP build only on amd64 Linux runners', function (): void {
        $jobs = cli_binary_workflow()['jobs'];

        // A local action exists only after checkout, which under workflow_call checks out the release commit.
        expect(array_slice(cli_binary_step_uses($jobs['build']), 0, 2))->toBe(['actions/checkout', './.github/actions/php']);

        foreach ($jobs as $name => $job) {
            $runners = isset($job['strategy']) ? array_column($job['strategy']['matrix']['include'], 'runner') : [$job['runs-on']];
            $usesPhp = in_array('./.github/actions/php', cli_binary_step_uses($job), true);

            foreach ($runners as $runner) {
                expect($usesPhp && $runner !== 'ubuntu-26.04')->toBeFalse("{$name} sets up PHP on {$runner}");
            }
        }
    });

    it('publishes only after every supported platform build succeeds', function (): void {
        $jobs = cli_release_workflow()['jobs'];

        expect($jobs['publish']['needs'])->toBe(['resolve', 'build', 'agent-linux', 'agent-macos'])
            ->and($jobs['build']['uses'])->toBe('./.github/workflows/orbit-cli-binary.yml')
            ->and(cli_binary_workflow()['permissions'])->toBe(['contents' => 'read'])
            ->and(cli_binary_workflow()['jobs']['build'])->not->toHaveKey('permissions');
    });
});
