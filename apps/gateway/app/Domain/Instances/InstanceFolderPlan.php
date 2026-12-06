<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Infrastructure\MachineSoftware\FolderPin;
use App\Infrastructure\MachineSoftware\InstanceFolders;
use App\Infrastructure\MachineSoftware\VitePlusHome;
use App\Infrastructure\MachineSoftware\VitePlusRuntimeLock;
use App\Models\Node;

/**
 * The two shared folders as a container host installs them (docs/reference/development-containers.md#shared-folders). A folder's
 * version is a digest of everything in it, so any change to a pin, a program path or a note is a new version beside the old one;
 * the host then flips the folder's `current` link to it. A Node whose containers mount the folders unshifted gets plans that say so.
 */
final readonly class InstanceFolderPlan
{
    /**
     * Temporary: Incus re-tunes a copied btrfs filesystem with `btrfstune -f -u`, which rewrites all its metadata (4.3 s for a
     * nested fleet's inner volume); `-f -m` changes only the metadata UUID (about 50 ms), as LXD does (canonical/lxd#15947). The
     * runtime folder's `bin` comes first in the Node's incusd PATH, so this wrapper turns exactly that call into `-m` and passes every
     * other call through. Remove it once Nodes run an Incus release that uses `-m` (https://github.com/lxc/incus/pull/4435).
     */
    public const string Btrfstune = "#!/bin/sh\n# Managed by Orbit. Temporary: remove once Incus uses btrfstune -m (lxc/incus#4435).\n"
        ."if [ \"$#\" -eq 3 ] && [ \"$1\" = -f ] && [ \"$2\" = -u ]; then\n  exec /usr/bin/btrfstune -f -m \"$3\"\nfi\n"
        ."exec /usr/bin/btrfstune \"$@\"\n";

    /**
     * Prints the Laravel application folder, the one with `artisan`, where a client starts `laravel-lsp` and sends its root URI
     * (docs/reference/development-containers.md#laravel-language-server): the application folder that a clone's Instance file names,
     * else the nearest folder at or above the given path (the working folder by default) with `artisan`, else the one folder below
     * that path with it. It reads the Instance file and the workspace only, so a Project holds no Orbit setting.
     */
    public const string LaravelLspRoot = "#!/bin/sh\n# Managed by Orbit. Prints the folder with the Laravel application's artisan, where laravel-lsp starts.\nset -eu\n"
        ."start=\${1:-.}\n"
        ."application=\$(sed -n 's/^ORBIT_APPLICATION=\"\\(.*\\)\"\$/\\1/p' ".InstanceContainer::InstanceFile." 2>/dev/null | sed 's/\\\\\\(.\\)/\\1/g')\n"
        ."if [ -n \"\$application\" ] && [ -f \"\$application/artisan\" ]; then\n  printf '%s\\n' \"\$application\"\n  exit 0\nfi\n"
        ."folder=\$(cd \"\$start\" && pwd -P)\n"
        ."while :; do\n  if [ -f \"\$folder/artisan\" ]; then\n    printf '%s\\n' \"\$folder\"\n    exit 0\n  fi\n"
        ."  [ \"\$folder\" = / ] && break\n  folder=\$(dirname \"\$folder\")\ndone\n"
        ."found=\$(find \"\$start\" \\( -name vendor -o -name node_modules -o -name .git \\) -prune -o -type f -name artisan -print)\n"
        ."if [ -n \"\$found\" ] && [ \"\$(printf '%s\\n' \"\$found\" | wc -l)\" -eq 1 ]; then\n"
        ."  cd \"\$(dirname \"\$found\")\" && pwd -P\n  exit 0\nfi\n"
        ."echo \"laravel-lsp-root: no one Laravel application (artisan) at, above or below \$start\" >&2\nexit 1\n";

    /** Where a development deploy step calls the program that installs the image's C toolchain in a default of an older image. */
    public const string BuildToolchainPath = InstanceHostIntent::RuntimeFolder.'/current/bin/install-build-toolchain';

    /**
     * Installs the C toolchain of the container image (InstanceImage::BuildPackages) in a container built from an older image, so
     * that the pinned Rust in this folder can link (docs/reference/development-containers.md#a-default-that-already-runs). It does
     * nothing while every package has the dpkg status `install ok installed`: `dpkg -s` also succeeds for a package that is only
     * unpacked or half configured, which a timeout can leave. Otherwise it finishes any unfinished setup (repairing it with
     * `apt-get -f install` when configuring fails), installs through the `sudo` of `agent`, whose development deploy step runs it,
     * and fails unless every package is then installed.
     */
    public static function buildToolchain(): string
    {
        return str_replace('{packages}', implode(' ', InstanceImage::BuildPackages), <<<'SH'
#!/bin/sh
# Managed by Orbit. Installs the C toolchain of the container image in a container built from an older image.
set -eu

PACKAGES="{packages}"

# A package is installed once dpkg finished its setup; `dpkg -s` also succeeds for an unpacked or half-configured one.
missing() {
    for package in $PACKAGES; do
        [ "$(dpkg-query -W -f='${Status}' "$package" 2>/dev/null)" = "install ok installed" ] || return 0
    done
    return 1
}

if ! missing; then
    exit 0
fi

# A deploy step runs as `agent`, whose passwordless sudo is the one root path of a container.
sudo -n apt-get update -qq

# Finish a setup that a timeout left half done. A package that is only unpacked may lack a dependency, so configuring fails and
# every retry would fail the same way: `apt-get -f install` fetches what is missing and repairs it, and configuring then runs again.
if ! sudo -n env DEBIAN_FRONTEND=noninteractive dpkg --configure -a; then
    sudo -n env DEBIAN_FRONTEND=noninteractive apt-get -f install -y -qq
    sudo -n env DEBIAN_FRONTEND=noninteractive dpkg --configure -a
fi
sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends $PACKAGES

if missing; then
    echo "install-build-toolchain: $PACKAGES are not all installed" >&2
    exit 1
fi

SH);
    }

    /**
     * @return array{runtime: array{path: string, version: string, parts: list<array<string, mixed>>},
     *     agent: array{path: string, version: string, parts: list<array<string, mixed>>, notes: array<string, string>}}
     */
    public static function for(InstanceFolders $folders, bool $shift = true, string $runtimeRoot = InstanceHostIntent::RuntimeFolder, bool $production = false): array
    {
        // Unshifted folders carry `shift: false`, so their versions differ: the agent's programs are open to everyone there.
        $mount = $shift ? [] : ['shift' => 'false'];
        // The production runtime folder of an app-prod Node leaves out the development tools, the parts the recipe marks
        // `dev_only`, with their programs and the scripts that serve them (docs/reference/production-containers.md#the-pinned-runtime).
        $pins = $production ? array_filter($folders->runtime, static fn (FolderPin $pin): bool => ! $pin->devOnly) : $folders->runtime;
        $runtime = ['path' => $runtimeRoot, 'parts' => [...self::parts($pins), ...self::php($folders)]];
        if ($folders->vitePlus instanceof VitePlusHome) {
            $runtime = self::vitePlus($runtime, $folders->vitePlus);
        }
        $runtime = [...$runtime, 'scripts' => ['btrfstune' => self::Btrfstune, ...($production ? [] : ['laravel-lsp-root' => self::LaravelLspRoot, 'install-build-toolchain' => self::buildToolchain()])], ...$mount];
        // A CLI only agent Nodes install, such as grok, stays out of the containers' agent folder.
        $agent = ['path' => InstanceHostIntent::AgentFolder, 'parts' => self::parts(array_filter($folders->agent, static fn (FolderPin $pin): bool => ! $pin->nodeOnly)),
            'notes' => InstanceNotes::all(), ...$mount];

        return ['runtime' => ['version' => self::version($runtime), ...$runtime], 'agent' => ['version' => self::version($agent), ...$agent]];
    }

    /**
     * Whether the containers on the Node mount the folders idmapped: the one rule for the profile, the start guard and the clone. An
     * idmapped mount fails a third level below the host, so an Instance fleet Node mounts them unshifted
     * (docs/reference/development-containers.md#instance-host-in-the-fleet).
     */
    public static function shift(Node $node): bool
    {
        return ! ContainerNodes::fleetNode($node);
    }

    /**
     * The read-only disk device of a shared folder in every container on the Node, as the profile mounts it.
     *
     * @return array<string, string>
     */
    public static function device(string $path, Node $node): array
    {
        return ['type' => 'disk', 'source' => $path, 'path' => $path, 'readonly' => 'true', 'shift' => self::shift($node) ? 'true' : 'false'];
    }

    /**
     * @param  array<string, FolderPin>  $pins
     * @return list<array{name: string, version: string, url: string, archive: string, sha256?: string, sha512?: string, bin: array<string, string>,
     *     trust_module?: array{source: string, path: string, library: string}, install?: array{argv: list<string>, remove: list<string>}, mirrors?: list<string>, max_seconds?: int}>
     */
    private static function parts(array $pins): array
    {
        $parts = [];
        foreach ($pins as $name => $pin) {
            $path = (string) parse_url($pin->artifact->location, PHP_URL_PATH);
            // A tarball, zip or Debian package is unpacked into the part's folder; any other artifact is the part's one file. A
            // package's libraries and fonts also go into the folder's `lib` and `fonts` (docs/reference/development-containers.md#browser-libraries-and-fonts).
            $archive = match (true) {
                preg_match('/\.(?:tar\.gz|tgz|tar\.xz)$/', $path) === 1 => 'tar',
                str_ends_with($path, '.zip') => 'zip',
                str_ends_with($path, '.deb') => 'deb',
                default => 'file',
            };
            $base = ['name' => (string) $name, 'version' => $pin->version, 'url' => $pin->artifact->location, 'archive' => $archive];
            $part = $pin->artifact->algorithm === 'sha256'
                ? [...$base, 'sha256' => $pin->artifact->digest, 'bin' => $pin->bin]
                : [...$base, 'sha512' => $pin->artifact->digest, 'bin' => $pin->bin];
            // An installer part runs its command in the unpacked archive; the folder keeps only what the command wrote into the part.
            if ($pin->install !== null) {
                $part['install'] = $pin->install;
            }
            // The host tries the mirrors before the pin's URL, and gives each attempt the part's time; neither key is there when unset.
            if ($pin->mirrors !== []) {
                $part['mirrors'] = $pin->mirrors;
            }
            if ($pin->maxSeconds !== null) {
                $part['max_seconds'] = $pin->maxSeconds;
            }
            // The trust module's package gives the folder only that module, at `TrustModule`, and nothing in `lib` or `fonts`
            // (docs/reference/development-containers.md#trust).
            $parts[] = $pin->trustModule === null ? $part : [...$part, 'trust_module' => ['source' => $pin->trustModule['path'],
                'path' => InstanceHostIntent::TrustModule, 'library' => $pin->trustModule['library']]];
        }

        return $parts;
    }

    /**
     * Each published static PHP build as the part `php/<version>`, which unpacks to `php/<version>/bin/{php,frankenphp}` and
     * `php/<version>/modules/<name>.so`. Its programs stay out of the folder's `bin`: an Instance picks its PHP version. The
     * install checks both binaries, and the CLI with each CLI-only extension, against `static_php`. A build whose SHA-256 the
     * recipe does not record yet has no bytes to install.
     *
     * @return list<array<string, mixed>>
     */
    private static function php(InstanceFolders $folders): array
    {
        $parts = [];
        foreach ($folders->php as $version => $build) {
            if ($build->artifact === null) {
                continue;
            }
            $parts[] = ['name' => "php/{$version}", 'version' => $build->phpVersion, 'url' => $build->artifact->location, 'archive' => 'tar',
                'sha256' => $build->artifact->digest, 'bin' => [],
                'static_php' => ['php_version' => $build->phpVersion, 'extensions' => $build->extensions, 'cli_extensions' => $build->cliExtensions]];
        }

        return $parts;
    }

    /**
     * The Vite+ part gives the folder no program of its own: its `vp` goes into a home that the host builds once at the stable path
     * `vite-plus/<digest>`, because the home holds absolute paths. Each folder version links `vite-plus-home` to it, and its `bin/vp`
     * runs `vp` from that home, which `VP_HOME` names in every container.
     *
     * @param  array{path: string, parts: list<array<string, mixed>>}  $runtime
     * @return array{path: string, parts: list<array<string, mixed>>, vite_plus: array<string, string>}
     */
    private static function vitePlus(array $runtime, VitePlusHome $home): array
    {
        $runtime['parts'] = array_map(static fn (array $part): array => $part['name'] === $home->part ? [...$part, 'bin' => []] : $part, $runtime['parts']);
        $lock = VitePlusRuntimeLock::read($home->vp);
        // The home is a digest of what goes into it: the `vp` release, the locked package and the Node release.
        $release = array_values(array_filter($runtime['parts'], static fn (array $part): bool => $part['name'] === $home->part));
        $digest = hash('sha256', json_encode([$release, $home->binary, hash('sha256', $lock), $home->node], JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR));

        return [...$runtime, 'vite_plus' => ['part' => $home->part, 'binary' => $home->binary, 'home' => $runtime['path'].'/vite-plus/'.substr($digest, 0, 12),
            'version' => $home->vp->version, 'node' => $home->node, 'lock' => $lock]];
    }

    /** @param  array<string, mixed>  $folder */
    private static function version(array $folder): string
    {
        return substr(hash('sha256', json_encode($folder, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)), 0, 12);
    }
}
