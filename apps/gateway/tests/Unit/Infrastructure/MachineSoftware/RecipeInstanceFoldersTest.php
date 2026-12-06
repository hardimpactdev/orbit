<?php

declare(strict_types=1);

use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Nodes\NodeDesiredConvergeInput;
use App\Infrastructure\MachineSoftware\RecipeLoader;
use Symfony\Component\Yaml\Yaml;

/** The shipped recipe with `$change` applied to its decoded document. */
function recipeWithInstances(Closure $change): string
{
    $document = json_decode((string) file_get_contents(dirname(__DIR__, 4).'/resources/machine-software/core.yaml'), true, flags: JSON_THROW_ON_ERROR);
    $change($document);

    return json_encode($document, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR);
}

it('reads the two shared folders, a tool part with the tool\'s own pin', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $node = $recipe->tools['node'];

    $parts = array_keys($recipe->instances->runtime);

    expect(array_values(array_filter($parts, static fn (string $name): bool => ! str_starts_with($name, 'browser-'))))
        ->toBe(['node', 'bun', 'deno', 'composer', 'ripgrep', 'laravel-lsp', 'phpactor', 'rust', 'cargo-nextest', 'php-data-bridge', 'vite-plus', 'chrome-headless-shell'])
        ->and($recipe->instances->runtime['chrome-headless-shell'])->toEqual($recipe->instances->agent['chrome-headless-shell'])
        ->and($recipe->instances->runtime['vite-plus']->artifact)->toBe($recipe->tools['vp-cli']->artifacts['amd64'])
        ->and($recipe->instances->runtime['vite-plus']->version)->toBe($recipe->tools['vp']->version)
        ->and($recipe->instances->runtime['vite-plus']->bin)->toBe(['vp' => 'vp'])
        ->and($recipe->instances->vitePlus?->part)->toBe('vite-plus')
        ->and($recipe->instances->vitePlus?->vp)->toBe($recipe->tools['vp'])
        ->and($recipe->instances->vitePlus?->node)->toBe($node->version)
        ->and(array_keys($recipe->instances->agent))->toBe(['t3', 'claude-code', 'codex', 'grok', 'antigravity', 'conn-server', 'chrome-headless-shell', 'agent-browser'])
        // grok installs only on agent Nodes, through its vp Tool: the containers' agent folder leaves it out.
        ->and([$recipe->instances->agent['grok']->version, $recipe->instances->agent['grok']->nodeOnly])->toBe(['1.0.52', true])
        ->and(array_column(InstanceFolderPlan::for($recipe->instances)['agent']['parts'], 'name'))->not->toContain('grok')
        ->and($recipe->instances->runtime['node']->artifact)->toBe($node->artifacts['amd64'])
        ->and($recipe->instances->runtime['node']->version)->toBe($node->version)
        ->and($recipe->instances->agent['claude-code']->artifact->algorithm)->toBe('sha512')
        ->and($recipe->instances->agent['codex']->bin)->toBe(['codex' => 'package/vendor/x86_64-unknown-linux-musl/bin/codex'])
        // The release tarball holds the one CLI binary, `antigravity`; containers call it `agy`.
        ->and($recipe->instances->agent['antigravity']->artifact->location)->toBe('https://github.com/google-antigravity/antigravity-cli/releases/download/'
            .$recipe->instances->agent['antigravity']->version.'/agy_cli_linux_x64.tar.gz')
        ->and($recipe->instances->agent['antigravity']->artifact->algorithm)->toBe('sha256')
        ->and($recipe->instances->agent['antigravity']->bin)->toBe(['agy' => 'antigravity'])
        ->and($recipe->instances->agent['conn-server']->artifact->location)->toStartWith('https://github.com/nckrtl/conn/releases/download/conn-server-v'.$recipe->instances->agent['conn-server']->version.'/')
        ->and($recipe->instances->agent['conn-server']->bin)->toBe(['conn-server' => 'conn-server-'.$recipe->instances->agent['conn-server']->version.'-linux-x64/conn-server']);
});

it('ships the Conn preview browser as a complete ZIP in the agent folder', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $parts = array_column(InstanceFolderPlan::for($recipe->instances)['agent']['parts'], null, 'name');

    expect($parts['chrome-headless-shell'])->toBe([
        'name' => 'chrome-headless-shell', 'version' => '157.0.8103.78',
        'url' => 'https://storage.googleapis.com/chrome-for-testing-public/157.0.8103.78/linux64/chrome-headless-shell-linux64.zip',
        'archive' => 'zip', 'sha256' => 'f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a',
        'bin' => ['chrome-headless-shell' => 'chrome-headless-shell-linux64/chrome-headless-shell'],
    ]);
});

it('keeps required container Conn independent of host rollout artifacts', function (): void {
    $text = recipeWithInstances(static fn () => null);
    $pin = json_decode($text, true, flags: JSON_THROW_ON_ERROR)['instances']['agent']['conn-server'];
    $recipe = new RecipeLoader()->decode($text);
    $parts = array_column(InstanceFolderPlan::for($recipe->instances)['agent']['parts'], null, 'name');

    expect($parts['conn-server'])->toMatchArray([
        'version' => $pin['version'], 'url' => $pin['artifacts']['amd64']['url'],
        'sha256' => $pin['artifacts']['amd64']['sha256'], 'bin' => $pin['bin'],
    ])->and($parts['conn-server']['url'])->toEndWith('-linux-x64.tar.gz');
});

it('rejects host rollout metadata in the container pin', function (string $field, mixed $value): void {
    $text = recipeWithInstances(static function (array &$recipe) use ($field, $value): void {
        $recipe['instances']['agent']['conn-server'][$field] = $value;
    });

    expect(fn () => new RecipeLoader()->decode($text))->toThrow(InvalidArgumentException::class, 'instances.agent.conn-server: expected exactly fields version, artifacts, bin');
})->with(['gate' => ['release_canary', true], 'Mac asset' => ['macos_arm64', []]]);

it('ships agent-browser as one pinned release binary in the agent folder, which opens the same headless Chrome', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $parts = array_column(InstanceFolderPlan::for($recipe->instances)['agent']['parts'], null, 'name');

    expect($parts['agent-browser'])->toBe([
        'name' => 'agent-browser', 'version' => '0.41.2',
        'url' => 'https://github.com/vercel-labs/agent-browser/releases/download/v0.41.2/agent-browser-linux-x64',
        'archive' => 'file', 'sha256' => 'c4351f3802ffa5254d8c69f20a52e2fcf56925c6016fcf4203db25a07d811379',
        'bin' => ['agent-browser' => 'agent-browser-linux-x64'],
    ])->and(InstanceContainer::browserEnvironment($recipe->instances))->toBe([
        'PLAYWRIGHT_BROWSERS_PATH' => '0',
        'AGENT_BROWSER_EXECUTABLE_PATH' => '/opt/orbit-agent/current/agent/chrome-headless-shell/chrome-headless-shell-linux64/chrome-headless-shell',
    ])->and(ContainerServer::Conn->dropIn($recipe->instances))->toContain('Environment=CONN_SERVER_BROWSER_PATH='.InstanceContainer::headlessChrome($recipe->instances)."\n");
});

it('pins the browser libraries and fonts as Debian packages of the recipe\'s Ubuntu snapshot, which give no program', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $browser = array_filter($recipe->instances->runtime, static fn (string $name): bool => str_starts_with($name, 'browser-'), ARRAY_FILTER_USE_KEY);
    $snapshot = json_decode((string) file_get_contents(dirname(__DIR__, 4).'/resources/machine-software/core.yaml'), true, flags: JSON_THROW_ON_ERROR)['ubuntu']['snapshot'];

    // What a headless Chromium links and the Ubuntu image lacks, with their own dependencies; and one sans, serif, mono and emoji set.
    expect(array_keys($browser))->toContain('browser-libnss3', 'browser-libnspr4', 'browser-libgbm1', 'browser-libxkbcommon0',
        'browser-libasound2t64', 'browser-fonts-dejavu-core', 'browser-fonts-liberation', 'browser-fonts-noto-color-emoji')
        // The GPU drivers stay out: libgbm loads them only on demand, and a headless browser in a container has no GPU.
        ->not->toContain('browser-mesa-libgallium', 'browser-libllvm21');
    foreach ($browser as $name => $part) {
        // Each part is a digest-pinned file of an Ubuntu snapshot: the recipe's own, or an earlier one whose file the digest still
        // names. Raising the recipe snapshot for its package pins does not move the runtime folder's files.
        expect(preg_match('#^https://snapshot\.ubuntu\.com/ubuntu/(\d{8}T\d{6}Z)/pool/.+\.deb$#', $part->artifact->location, $match))->toBe(1)
            ->and($part->bin)->toBe([])
            ->and($part->artifact->algorithm)->toBe('sha256')
            ->and(strcmp($match[1], $snapshot) <= 0)->toBeTrue("{$name} comes from snapshot {$match[1]}, after the recipe's {$snapshot}");
    }
    expect(array_column(InstanceFolderPlan::for($recipe->instances)['runtime']['parts'], 'archive', 'name')['browser-libnss3'])->toBe('deb');
});

it('gives the runtime folder one trust module for Chromium, at its own path outside lib, with the exact library it needs', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $part = $recipe->instances->runtime['browser-p11-kit-modules'];
    $plan = array_column(InstanceFolderPlan::for($recipe->instances)['runtime']['parts'], null, 'name');

    // docs/reference/development-containers.md#trust: p11-kit's trust module reads the system bundle; the package pins its own
    // library at its own version, so the part's version is the one the container's libp11-kit0 must have.
    expect($part->version)->toBe('0.26.2-2')
        ->and($part->trustModule)->toBe(['path' => 'usr/lib/x86_64-linux-gnu/pkcs11/p11-kit-trust.so', 'library' => 'libp11-kit0'])
        ->and($part->artifact->location)->toBe('https://snapshot.ubuntu.com/ubuntu/20261103T000000Z/pool/main/p/p11-kit/p11-kit-modules_0.26.2-2_amd64.deb')
        ->and($part->artifact->digest)->toBe('633ac53737f9a284acc3df4d1d717857902fe04a222f19331c7b18092fe2448b')
        ->and($plan['browser-p11-kit-modules']['trust_module'])->toBe(['source' => 'usr/lib/x86_64-linux-gnu/pkcs11/p11-kit-trust.so',
            'path' => 'pkcs11/p11-kit-trust.so', 'library' => 'libp11-kit0'])
        // Only this part names a module; no other part changes its shape.
        ->and(array_keys(array_filter($plan, static fn (array $entry): bool => isset($entry['trust_module']))))->toBe(['browser-p11-kit-modules'])
        ->and(str_starts_with($plan['browser-p11-kit-modules']['trust_module']['path'], 'lib/'))->toBeFalse();
});

it('pins the official laravel/lsp PHAR as the runtime folder\'s `laravel-lsp`, which runs on the container\'s own `php`', function (): void {
    $lsp = new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances->runtime['laravel-lsp'];

    expect($lsp->version)->toBe('0.0.32')
        ->and($lsp->bin)->toBe(['laravel-lsp' => 'laravel-lsp'])
        ->and($lsp->artifact->location)->toBe('https://github.com/laravel/lsp/releases/download/v0.0.32/laravel-lsp')
        ->and($lsp->artifact->algorithm)->toBe('sha256')
        ->and($lsp->artifact->digest)->toBe('86d43f017b2247f1da428891a84a7db66d1f4443a0858301fe3a0d38482c5a51');
});

it('pins the Phpactor PHAR as the runtime folder\'s `phpactor`, which a Laravel default\'s seed runs for its symbol index', function (): void {
    $phpactor = new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances->runtime['phpactor'];

    expect($phpactor->version)->toBe('2026.11.22.0')
        ->and($phpactor->bin)->toBe(['phpactor' => 'phpactor.phar'])
        ->and($phpactor->artifact->location)->toBe('https://github.com/phpactor/phpactor/releases/download/2026.11.22.0/phpactor.phar')
        ->and($phpactor->artifact->algorithm)->toBe('sha256')
        ->and($phpactor->artifact->digest)->toBe('1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659')
        // Development tools only: the production runtime folder leaves both language-tool PHARs out.
        ->and($phpactor->devOnly)->toBeTrue()
        ->and(new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances->runtime['laravel-lsp']->devOnly)->toBeTrue()
        ->and(new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances->runtime['composer']->devOnly)->toBeFalse();
});

it('ships the standalone Rust toolchain as an installer part of the runtime folder, with the compiler, Cargo, Clippy and rustfmt linked into bin', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $rust = $recipe->instances->runtime['rust'];
    $part = array_column(InstanceFolderPlan::for($recipe->instances)['runtime']['parts'], null, 'name')['rust'];

    expect($rust->version)->toBe('1.100.1')
        ->and($rust->devOnly)->toBeTrue()
        ->and($rust->artifact->location)->toBe('https://static.rust-lang.org/dist/2026-11-27/rust-1.100.1-x86_64-unknown-linux-gnu.tar.xz')
        ->and($rust->artifact->digest)->toBe('cf0d1dc00dbccc0bc63ec0bdb3da8bafe3e969cb3fbfa36dc5e6205467a50fea')
        ->and($rust->install)->toBe(['argv' => ['sh', 'rust-1.100.1-x86_64-unknown-linux-gnu/install.sh', '--prefix={part}/rust', '--disable-ldconfig',
            '--components=rustc,cargo,rust-std-x86_64-unknown-linux-gnu,clippy-preview,rustfmt-preview'],
            // The installer's records hold the staging path, so a version built at another path would differ from this one.
            'remove' => ['rust/lib/rustlib/install.log', 'rust/lib/rustlib/manifest-*', 'rust/lib/rustlib/uninstall.sh']])
        ->and(array_keys($rust->bin))->toBe(['cargo', 'rustc', 'rustdoc', 'rustfmt', 'cargo-fmt', 'cargo-clippy', 'clippy-driver'])
        ->and(array_values(array_unique(array_map(static fn (string $path): string => dirname($path), $rust->bin))))->toBe(['rust/bin'])
        // The plan carries the installer next to the pin; a part without one has no `install` key.
        ->and($part['archive'])->toBe('tar')
        ->and($part['install'])->toBe($rust->install)
        ->and(InstanceFolderPlan::for($recipe->instances)['runtime']['parts'][0])->not->toHaveKey('install');
});

it('pins cargo-nextest 0.9.105 as a development part whose tarball holds the one program', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $nextest = $recipe->instances->runtime['cargo-nextest'];

    expect($nextest->version)->toBe('0.9.105')
        ->and($nextest->devOnly)->toBeTrue()
        ->and($nextest->bin)->toBe(['cargo-nextest' => 'cargo-nextest'])
        ->and($nextest->install)->toBeNull()
        ->and($nextest->artifact->location)->toBe('https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.105/cargo-nextest-0.9.105-x86_64-unknown-linux-gnu.tar.gz')
        ->and($nextest->artifact->digest)->toBe('5c578aaf83b676e84af24f8f544ac2ad2408f789f6722a34ed4160c1bc5664ab');
});

it('leaves the Rust toolchain and nextest out of the production runtime folder', function (): void {
    $instances = new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances;
    $development = array_column(InstanceFolderPlan::for($instances)['runtime']['parts'], 'name');
    $production = array_column(InstanceFolderPlan::for($instances, production: true)['runtime']['parts'], 'name');

    expect($development)->toContain('rust', 'cargo-nextest')
        ->and($production)->not->toContain('rust')->not->toContain('cargo-nextest');
});

it('changes the runtime folder version with the installer command', function (): void {
    $before = InstanceFolderPlan::for(new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances)['runtime']['version'];
    $after = InstanceFolderPlan::for(new RecipeLoader()->decode(recipeWithInstances(static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][4] = '--components=rustc,cargo,rust-std-x86_64-unknown-linux-gnu';
    }))->instances)['runtime']['version'];

    expect($after)->not->toBe($before);
});

it('refuses a malformed installer', function (Closure $change, string $message): void {
    expect(fn () => new RecipeLoader()->decode(recipeWithInstances($change)))
        ->toThrow(InvalidArgumentException::class, $message);
})->with([
    'an installer that is not an object' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install'] = ['sh', 'install.sh', '--prefix={part}'];
    }, 'instances.runtime.rust.install: expected an object.'],
    'an installer without its records' => [static function (array &$recipe): void {
        unset($recipe['instances']['runtime']['rust']['install']['remove']);
    }, 'instances.runtime.rust.install: expected exactly fields argv, remove'],
    'an argument vector that is not a list' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'] = 'sh install.sh';
    }, 'instances.runtime.rust.install.argv: expected a list.'],
    'an empty vector' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'] = [];
    }, 'instances.runtime.rust.install.argv: expected a program name first'],
    'a program that is a path' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][0] = '/bin/sh';
    }, 'instances.runtime.rust.install.argv: expected a program name first'],
    'no folder to fill' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][2] = '--prefix=rust';
    }, 'instances.runtime.rust.install.argv: expected {part}, the folder that the installer fills.'],
    'another placeholder' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][2] = '--prefix={part}/{home}';
    }, 'is not a flag, a word or a path below the scratch folder or {part}'],
    'an argument out of the part' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][2] = '--prefix={part}/../escape';
    }, 'is not a flag, a word or a path below'],
    'an option value that climbs out of the scratch folder' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][3] = '--libdir=../../lib';
    }, 'is not a flag, a word or a path below'],
    'an argument at the root' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][1] = '/etc/install.sh';
    }, 'is not a flag, a word or a path below'],
    'an option that writes outside, beside a valid prefix' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = '--bindir=/usr/local/bin';
    }, '[--bindir=/usr/local/bin] is not a flag, a word or a path below'],
    'an option value at the root, whatever its name' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = '--destdir=/';
    }, '[--destdir=/] is not a flag, a word or a path below'],
    'a path in a list value at the root' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][4] = '--components=rustc,/etc';
    }, 'is not a flag, a word or a path below'],
    'a path attached to a short option' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = '-C/etc';
    }, '[-C/etc] is not a flag, a word or a path below'],
    'a placeholder inside a word' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = '--x=a{part}';
    }, '[--x=a{part}] is not a flag, a word or a path below'],
    'a home folder' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = '--prefix=~/rust';
    }, 'is not a flag, a word or a path below'],
    'an argument with a space' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][3] = '--disable ldconfig';
    }, 'is not a flag, a word or a path below'],
    'a record outside the part' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['remove'][0] = '../install.log';
    }, 'is not a path inside the part that holds a name'],
    'a record at the root' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['remove'][0] = '/rust/lib/rustlib/install.log';
    }, 'is not a path inside the part that holds a name'],
    'a record that matches every file' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['remove'][0] = 'rust/*';
    }, 'is not a path inside the part that holds a name'],
    'a glob outside the last segment' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['rust']['install']['remove'][0] = 'rust/*/install.log';
    }, 'is not a path inside the part that holds a name'],
    'an installer for a single file' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['laravel-lsp']['install'] = ['argv' => ['sh', 'install.sh', '--prefix={part}'], 'remove' => []];
    }, 'instances.runtime.laravel-lsp.install: expected a tarball or ZIP part.'],
    'an installer on a tool part' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['node']['install'] = ['argv' => ['sh', 'install.sh', '--prefix={part}'], 'remove' => []];
    }, 'instances.runtime.node: expected exactly fields tool, bin'],
]);

it('accepts the shapes that the Rust installer needs', function (string $argument): void {
    $loaded = new RecipeLoader()->decode(recipeWithInstances(static function (array &$recipe) use ($argument): void {
        $recipe['instances']['runtime']['rust']['install']['argv'][] = $argument;
    }));

    expect($loaded->instances->runtime['rust']->install['argv'])->toContain($argument);
})->with(['a flag' => '--disable-verify', 'a path below the part' => '--bindir={part}/rust/bin', 'a relative value' => '--libdir=lib',
    'a list' => '--without=docs,rust-docs', 'a bare word' => 'nightly']);

it('gives the Rust tarball, 211 MB, a fetch budget of its own, and leaves the other parts to the host\'s default', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $parts = array_column(InstanceFolderPlan::for($recipe->instances)['runtime']['parts'], null, 'name');

    expect($recipe->instances->runtime['rust']->maxSeconds)->toBe(1600)
        ->and($parts['rust']['max_seconds'])->toBe(1600)
        ->and($recipe->instances->runtime['cargo-nextest']->maxSeconds)->toBeNull()
        ->and($parts['cargo-nextest'])->not->toHaveKey('max_seconds')->not->toHaveKey('mirrors')
        ->and($recipe->instances->runtime['rust']->mirrors)->toBe([]);
});

it('carries the mirrors and the time limit of a part into its plan, and into the folder version', function (): void {
    $withMirror = static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = ['https://mirror.test/ripgrep.tar.gz', 'https://other.test/ripgrep.tar.gz'];
        $recipe['instances']['runtime']['ripgrep']['max_seconds'] = 900;
    };
    $plain = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $mirrored = new RecipeLoader()->decode(recipeWithInstances($withMirror));
    $part = array_column(InstanceFolderPlan::for($mirrored->instances)['runtime']['parts'], null, 'name')['ripgrep'];

    expect($mirrored->instances->runtime['ripgrep']->mirrors)->toBe(['https://mirror.test/ripgrep.tar.gz', 'https://other.test/ripgrep.tar.gz'])
        ->and($mirrored->instances->runtime['ripgrep']->maxSeconds)->toBe(900)
        // The pin's own URL stays the part's `url`; the host tries the mirrors before it.
        ->and($part['url'])->toBe($plain->instances->runtime['ripgrep']->artifact->location)
        ->and($part['mirrors'])->toBe(['https://mirror.test/ripgrep.tar.gz', 'https://other.test/ripgrep.tar.gz'])
        ->and($part['max_seconds'])->toBe(900)
        ->and(InstanceFolderPlan::for($mirrored->instances)['runtime']['version'])->not->toBe(InstanceFolderPlan::for($plain->instances)['runtime']['version']);
});

it('holds the budget of a part to what the roles phase of an Instance host can take, with the retries and delays of the fetch task', function (): void {
    $task = collect(Yaml::parseFile(base_path('../../swamp/ansible/tasks/instance-folder.yml')))->pluck('block')->flatten(1)->firstWhere('name', 'Fetch the pinned artifacts');
    $retries = $task['vars']['folder_fetch_retries'];
    $delays = $retries * $task['vars']['folder_fetch_delay'];

    // The ceiling and the default budget, and every budget in the recipe, are whole fetches: every run and every delay between them.
    expect(RecipeLoader::MaxFetchSeconds + $delays)->toBeLessThanOrEqual(NodeDesiredConvergeInput::InstanceHostRolesSeconds)
        ->and($task['vars']['folder_fetch_seconds'] + $delays)->toBeLessThanOrEqual(NodeDesiredConvergeInput::InstanceHostRolesSeconds)
        // Each run of the task keeps the 30 seconds that a try is worth, from the lowest budget a part may set.
        ->and(intdiv(RecipeLoader::MinFetchSeconds, $retries + 1))->toBeGreaterThanOrEqual(30)
        ->and(intdiv($task['vars']['folder_fetch_seconds'], $retries + 1))->toBeGreaterThanOrEqual(30)
        ->and($task['retries'])->toBe('{{ folder_fetch_retries }}');
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    foreach ([...$recipe->instances->runtime, ...$recipe->instances->agent] as $pin) {
        if ($pin->maxSeconds !== null) {
            expect($pin->maxSeconds)->toBeBetween(RecipeLoader::MinFetchSeconds, RecipeLoader::MaxFetchSeconds)
                ->and(($retries + 1) * intdiv($pin->maxSeconds, $retries + 1) + $delays)->toBeLessThanOrEqual(NodeDesiredConvergeInput::InstanceHostRolesSeconds);
        }
    }
    // The Rust tarball, 211 MB: four runs of 400 seconds, and a resumed run is not cut where the first was.
    expect($recipe->instances->runtime['rust']->maxSeconds)->toBe(1600)
        ->and(intdiv(1600, $retries + 1))->toBe(400);
});

it('refuses a malformed mirror list or fetch budget', function (Closure $change, string $message): void {
    expect(fn () => new RecipeLoader()->decode(recipeWithInstances($change)))
        ->toThrow(InvalidArgumentException::class, $message);
})->with([
    'mirrors that are not a list' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = 'https://mirror.test/rg.tar.gz';
    }, 'instances.runtime.ripgrep.mirrors: expected a list.'],
    'an empty mirror list' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = [];
    }, 'instances.runtime.ripgrep.mirrors: expected at least one URL, or no field.'],
    'a mirror over plain HTTP' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = ['http://mirror.test/rg.tar.gz'];
    }, 'is not an HTTPS URL other than the pin\'s own'],
    'a mirror with credentials' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = ['https://user:secret@mirror.test/rg.tar.gz'];
    }, 'is not an HTTPS URL other than the pin\'s own'],
    'a mirror with a fragment' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = ['https://mirror.test/rg.tar.gz#x'];
    }, 'is not an HTTPS URL other than the pin\'s own'],
    'a mirror that is the pin\'s own URL' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = [$recipe['instances']['runtime']['ripgrep']['artifacts']['amd64']['url']];
    }, 'is not an HTTPS URL other than the pin\'s own'],
    'the same mirror twice' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['mirrors'] = ['https://mirror.test/rg.tar.gz', 'https://mirror.test/rg.tar.gz'];
    }, 'instances.runtime.ripgrep.mirrors: duplicate list entry.'],
    'a budget under 120 seconds, which leaves a run under 30' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['max_seconds'] = 119;
    }, 'instances.runtime.ripgrep.max_seconds: expected whole seconds from 120 to 1600.'],
    'a budget over the ceiling that the roles phase holds' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['max_seconds'] = 1601;
    }, 'instances.runtime.ripgrep.max_seconds: expected whole seconds from 120 to 1600.'],
    'a budget that is text' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['max_seconds'] = '600';
    }, 'instances.runtime.ripgrep.max_seconds: expected whole seconds from 120 to 1600.'],
    'a budget that is not whole' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['max_seconds'] = 600.5;
    }, 'instances.runtime.ripgrep.max_seconds: expected whole seconds from 120 to 1600.'],
    'mirrors on a tool part, which has the tool\'s own pin' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['node']['mirrors'] = ['https://mirror.test/node.tar.gz'];
    }, 'instances.runtime.node: expected exactly fields tool, bin'],
]);

it('reads a part without `bin` as files that give the folder no program', function (): void {
    $bridge = new RecipeLoader()->decode(recipeWithInstances(static fn () => null))->instances->runtime['php-data-bridge'];

    expect($bridge->bin)->toBe([])
        ->and($bridge->version)->toBe('0.3.1')
        ->and($bridge->artifact->location)->toBe('https://github.com/nckrtl/php-data-bridge/releases/download/v0.3.1/php-data-bridge.tar.gz');
});

it('publishes Deno from the Node pin in the shared runtime and changes only that folder version', function (): void {
    $recipe = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $withoutDeno = new RecipeLoader()->decode(recipeWithInstances(static function (array &$recipe): void {
        unset($recipe['instances']['runtime']['deno']);
    }));

    $plan = InstanceFolderPlan::for($recipe->instances);
    $before = InstanceFolderPlan::for($withoutDeno->instances);
    $parts = array_column($plan['runtime']['parts'], null, 'name');
    $deno = $recipe->tools['deno'];

    expect($parts)->toHaveKey('deno');
    expect($parts['deno'])->toBe([
        'name' => 'deno', 'version' => $deno->version, 'url' => $deno->artifacts['amd64']->location,
        'archive' => 'zip', 'sha256' => $deno->artifacts['amd64']->digest, 'bin' => ['deno' => 'deno'],
    ]);
    expect($plan['runtime']['version'])->not->toBe($before['runtime']['version'])
        ->and($plan['agent'])->toBe($before['agent'])
        ->and($recipe->identity)->toBe($withoutDeno->identity);
});

it('keeps the shared folders out of the software identity, so a new T3 rebuilds no task image', function (): void {
    $before = new RecipeLoader()->decode(recipeWithInstances(static fn () => null));
    $after = new RecipeLoader()->decode(recipeWithInstances(static function (array &$recipe): void {
        $recipe['instances']['agent']['t3']['version'] = '0.1.8';
        $recipe['instances']['agent']['t3']['artifacts']['amd64'] = ['url' => 'https://github.com/pingdotgg/t3code/releases/download/v0.1.8/t3-0.1.8-linux-x64.tar.gz', 'sha256' => str_repeat('b', 64)];
    }));

    expect($after->identity)->toBe($before->identity)
        ->and($after->instances->agent['t3']->version)->toBe('0.1.8');
});

it('refuses a malformed folder part', function (Closure $change, string $message): void {
    expect(fn () => new RecipeLoader()->decode(recipeWithInstances($change)))
        ->toThrow(InvalidArgumentException::class, $message);
})->with([
    'no instances' => [static function (array &$recipe): void {
        unset($recipe['instances']);
    }, 'expected exactly fields'],
    'a third folder' => [static function (array &$recipe): void {
        $recipe['instances']['extra'] = [];
    }, 'instances: expected exactly fields runtime, agent, php'],
    'a program twice' => [static function (array &$recipe): void {
        $recipe['instances']['agent']['codex']['bin']['claude'] = 'x';
    }, 'is not a new lower-case program name'],
    'a path out of the artifact' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['bin']['rg'] = '../../etc/passwd';
    }, 'expected a relative path inside the artifact'],
    'a dev_only marker that is not true' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['phpactor']['dev_only'] = false;
    }, 'instances.runtime.phpactor.dev_only: expected true, or no field'],
    'no program' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['ripgrep']['bin'] = new stdClass;
    }, 'expected at least one program'],
    'a tool part without programs' => [static function (array &$recipe): void {
        unset($recipe['instances']['runtime']['node']['bin']);
    }, 'instances.runtime.node.bin: expected an object'],
    'a part without programs and with an unknown field' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['php-data-bridge']['extra'] = 'x';
    }, 'instances.runtime.php-data-bridge: expected exactly fields version, artifacts; got version, artifacts, extra.'],
    'an Ubuntu tool' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['node']['tool'] = 'composer';
    }, 'expected an artifact tool of the recipe'],
    'a channel URL' => [static function (array &$recipe): void {
        $recipe['instances']['agent']['t3']['artifacts']['amd64']['url'] = 'https://github.com/pingdotgg/t3code/releases/latest/download/t3-linux-x64.tar.gz';
    }, 'expected the exact version in an immutable release URL'],
    'a short digest' => [static function (array &$recipe): void {
        $recipe['instances']['agent']['t3']['artifacts']['amd64']['sha256'] = 'abc';
    }, 'expected 64 lowercase hexadecimal characters'],
    'Vite+ in the agent folder' => [static function (array &$recipe): void {
        $recipe['instances']['agent']['vite-plus'] = $recipe['instances']['runtime']['vite-plus'];
    }, "expected the runtime folder's one Vite+ part, with the one program vp"],
    'no Vite+' => [static function (array &$recipe): void {
        unset($recipe['instances']['runtime']['vite-plus']);
    }, 'instances.runtime: expected a Vite+ part, the recipe tool vp-cli.'],
    'Vite+ with a second program' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['vite-plus']['bin']['vpx'] = 'vp';
    }, "expected the runtime folder's one Vite+ part, with the one program vp"],
    'no trust module' => [static function (array &$recipe): void {
        unset($recipe['instances']['runtime']['browser-p11-kit-modules']['trust_module']);
    }, 'instances.runtime: expected exactly one part with a trust_module.'],
    'two trust modules' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['browser-libnss3']['trust_module'] = $recipe['instances']['runtime']['browser-p11-kit-modules']['trust_module'];
    }, 'instances.runtime: expected exactly one part with a trust_module.'],
    'a trust module in the agent folder' => [static function (array &$recipe): void {
        $recipe['instances']['agent']['p11-kit'] = $recipe['instances']['runtime']['browser-p11-kit-modules'];
    }, 'instances.agent.p11-kit.trust_module: expected a Debian package part of the runtime folder.'],
    'a trust module of a tarball' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['php-data-bridge']['trust_module'] = $recipe['instances']['runtime']['browser-p11-kit-modules']['trust_module'];
        unset($recipe['instances']['runtime']['browser-p11-kit-modules']);
    }, 'instances.runtime.php-data-bridge.trust_module: expected a Debian package part of the runtime folder.'],
    'a trust module out of the package' => [static function (array &$recipe): void {
        $recipe['instances']['runtime']['browser-p11-kit-modules']['trust_module']['path'] = '../../etc/p11-kit-trust.so';
    }, 'expected a relative path to a module inside the package'],
    'an empty folder' => [static function (array &$recipe): void {
        $recipe['instances']['agent'] = new stdClass;
    }, 'instances.agent: expected at least one part'],
]);
