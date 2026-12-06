<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Infrastructure\MachineSoftware\CurrentRecipe;

/**
 * The container image of a development Instance (docs/reference/development-containers.md#inside-a-container): the stock Ubuntu image
 * with the OS packages the runtime needs, `agent` in the stock app group `www-data`, passwordless sudo for `agent` alone, the firewall of the model route
 * and T3's port, the egress proxy for everything and no DNS, `hidepid`, and the T3 unit, which starts only once the create flow writes `/etc/orbit/instance`. No PHP, Node or agent
 * software: those come from the shared folders. The host builds it once per alias, a digest of this whole definition.
 *
 * A Node with nested-fleet hosting on also builds the nested-fleet variant (docs/reference/development-containers.md#the-nested-fleet-image):
 * the same image with the pinned inner Incus, `agent` in `incus-admin`, user namespaces, root's subordinate IDs,
 * the AppArmor marker, `orbit` and `work` for the inner fleet, a firewall rule that keeps the app off the inner fleet's networks and leaves the inner Incus's own tables alone,
 * `zstd` for the inner fleet's archives, and a network wait that does not ask for the DNS the container never gets.
 */
final readonly class InstanceImage
{
    public const string StableAlias = 'orbit-instance';

    public const string NestedAlias = 'orbit-instance-nested';

    /** The nested-fleet variant's network wait (self::nestedFiles). */
    public const string NestedWaitOnline = '/etc/systemd/system/systemd-networkd-wait-online.service.d/90-orbit-no-dns.conf';

    /**
     * The nested-fleet variant's packages beyond the normal ones: the tunnel to its fleet, the fleet's database client,
     * `zstd` for the `.tar.zst` archives of an inner fleet's containers, and `btrfs-progs` for the inner Incus's btrfs pool on the
     * inner volume (NestedFleetInnerVolume).
     */
    public const array NestedPackages = ['wireguard-tools', 'sqlite3', 'zstd', 'btrfs-progs'];

    /**
     * The C toolchain that the pinned Rust in the runtime folder links with (docs/reference/development-containers.md#the-rust-toolchain): `gcc` is the `cc`
     * that rustc calls as its linker and that C build scripts compile with (`ring`, `libsqlite3-sys`, `pcre2-sys`), `libc6-dev` holds the C
     * library's headers and start files, and `binutils` holds `ld` and `ar`. `pkg-config` is not here: the Rust Gateway builds
     * without it, as those crates compile their own bundled C. An existing default installs them with the program `install-build-toolchain` of the runtime folder, which a development deploy step runs
     * (docs/reference/development-containers.md#a-default-that-already-runs); InstanceFolderPlan builds that program from this list.
     */
    public const array BuildPackages = ['gcc', 'libc6-dev', 'binutils'];

    /**
     * OS packages beyond the stock image: the firewall, ACLs on the workspace, Git for the workspace repository, sudo for
     * `agent`'s grant (self::SudoGrant), `dig`, which the Swamp fixtures run as CI runners do (tools/ci-runners/setup.sh), and the
     * build toolchain (self::BuildPackages). The stock image ships sudo too, so a container of an older image has it.
     */
    public const array Packages = ['acl', 'git', 'nftables', 'sudo', 'bind9-dnsutils', ...self::BuildPackages];

    /**
     * `agent`'s passwordless sudo in every container, normal and nested (ADR 0268, amendment): the only sudo path an image keeps.
     * `www-data` has none. Containers hold only dev-scoped keys, so root in one reads nothing of production grade.
     */
    public const string SudoGrant = '/etc/sudoers.d/orbit-agent';

    /**
     * Root's one swap file that moves an older container's app account from `orbit` to `www-data` (ADR 0268 second amendment,
     * docs/reference/development-containers.md#the-app-users-name). Every path runs it before its first command as `www-data`.
     */
    public const string AppUserSwap = '/usr/local/libexec/orbit-app-user';

    /** Root's refresher of the public GitHub read token for Composer (docs/reference/development-containers.md#github-read-token). */
    public const string GitHubToken = '/usr/local/libexec/orbit-github-token';

    public const string NestedAppGuard = 'ip daddr { '.NestedFleetLayout::WireGuardSubnet.', '.NestedFleetLayout::Subnet.' } meta skuid { '.InstanceHostIntent::AppUid.', '.InstanceHostIntent::OrbitUid.' } drop';

    /**
     * The environment of every program from the runtime folder: Vite+ links the prepared runtime from its writable home,
     * where it can install the Project's package manager without changing the pinned runtime.
     */
    public const array RuntimeEnvironment = ['VP_HOME' => '/var/lib/orbit/vite-plus-home', 'VP_NO_UPDATE_CHECK' => '1'];

    /**
     * The `PATH` of units, login shells and `incus exec` sessions: the runtime folder's programs, such as `composer`, before the
     * system's. The container phase links the Project's `php` into `/usr/local/bin` (InstanceContainer::intent), so it is on it too.
     */
    public const string Path = InstanceHostIntent::RuntimeFolder.'/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin';

    /** A login shell puts the same folders before the PATH it inherits. */
    public const string ShellPath = InstanceHostIntent::RuntimeFolder.'/current/bin:/usr/local/bin:$PATH';

    /**
     * The normal image, or with `$incus` (MachineRecipe::incus) the nested-fleet variant. The normal definition never depends on it.
     *
     * @param  array{line: string, packages: list<array{name: string, sha256: string, urls: list<string>}>}|null  $incus
     * @return array{alias: string, packages: list<string>, incus?: list<array{name: string, sha256: string, urls: list<string>}>, prepare: string,
     *     files: list<array{path: string, content: string, uid: int, gid: int, mode: string}>, browser_trust: array<string, mixed>,
     *     finish: list<list<string>>}
     */
    public static function for(string $gateway, ?array $incus = null): array
    {
        $nested = $incus !== null;
        $image = [
            'packages' => $nested ? [...self::Packages, ...self::NestedPackages] : self::Packages,
            // The inner Incus from its pinned artifacts; the metapackage `incus` would pull the VM tools a container cannot run.
            ...($nested ? ['incus' => array_values(array_filter($incus['packages'], static fn (array $package): bool => $package['name'] !== 'incus'))] : []),
            // Users, the workspace and the leftovers of the stock image. The stock `ubuntu` user holds uid 1000 and a sudo grant, and
            // cloud-init would make it again at each new Instance's first boot, so it is off; the network keeps its DHCP setup.
            // Cloud-init also made the group `lxd` for that user, and it took gid 1000, which no group of a container holds.
            'prepare' => self::prepare($nested).($nested ? "usermod --append --groups incus-admin agent\n" : ''),
            'files' => [
                self::firewallFile($gateway, $nested),
                ['path' => '/etc/systemd/system/t3.service', 'content' => self::t3Unit(), 'uid' => 0, 'gid' => 0, 'mode' => '0640'],
                ...($nested ? self::nestedFiles() : [
                    ['path' => '/etc/sysctl.d/90-orbit-no-userns.conf', 'content' => "# Managed by Orbit.\nuser.max_user_namespaces = 0\n", 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
                ]),
                ...self::egress($gateway),
                ...self::shared(),
                // The container environment for units (T3, its agents and every Orbit Process) and login shells; the Instance profile
                // gives it to `incus exec` sessions. With apt's proxy setting these name the Node's egress proxy (self::proxyFiles).
                // A login shell keeps the PATH it inherits, such as the agent folder that T3's unit gives `agent`.
                ...self::runtimeFiles($gateway),
                // Codex reads its update check only from its own configuration; the create flow adds the model provider.
                ['path' => '/home/agent/.codex/config.toml', 'content' => "check_for_update_on_startup = false\n",
                    'uid' => InstanceHostIntent::AgentUid, 'gid' => InstanceHostIntent::AgentUid, 'mode' => '0600'],
            ],
            // The build writes it after it checked the module's library in the image (docs/reference/development-containers.md#trust).
            'browser_trust' => self::browserTrust(),
            'finish' => [
                ['systemctl', 'enable', 'nftables.service', 't3.service'],
                // The build has pushed the Node's Orbit root CA (docs/reference/development-containers.md#trust): the bundle and the
                // links in /etc/ssl/certs. It is part of the definition, so an image without the root gets a new name and is built again.
                ['update-ca-certificates'],
                ['apt-get', 'clean'],
                ['find', '/var/lib/apt/lists', '-mindepth', '1', '-delete'],
                // The build container has booted, so it holds a machine-id, and every container of the image would share it. An empty
                // file makes each container write its own at its first start; a missing file would make that start a systemd first
                // boot, which resets the units to their presets.
                ['truncate', '--size', '0', '/etc/machine-id'],
                // D-Bus links its copy to that file. A copy that is a file of its own would keep the old id.
                ['sh', '-c', 'if [ -f /var/lib/dbus/machine-id ] && [ ! -L /var/lib/dbus/machine-id ]; then rm /var/lib/dbus/machine-id; fi'],
                // The build container may not see the runtime folder's `lib`. Without a cache, the stock `ldconfig.service` builds one
                // at each new container's first start, with the runtime folder mounted.
                ['rm', '-f', '/etc/ld.so.cache'],
            ],
        ];

        // A package's download URLs are transport alternatives for the same digest, so they do not name the image.
        $named = $nested ? [...$image, 'incus' => array_map(static fn (array $package): array => ['name' => $package['name'], 'sha256' => $package['sha256']], $image['incus'] ?? [])] : $image;

        // The files that name the Node's egress proxy are written into every existing container too (the Node converge), and into every
        // clone before its first start (InstanceContainer::bootFiles): a seed built on another Node holds that Node's address. The mark
        // is no part of the definition, so the image keeps its name.
        $image['files'] = array_map(static fn (array $file): array => in_array($file['path'], self::ProxyPaths, true) ? [...$file, 'existing' => true] : $file, $image['files']);

        return ['alias' => ($nested ? self::NestedAlias : self::StableAlias).'-'.substr(hash('sha256', json_encode($named, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)), 0, 12), ...$image];
    }

    /**
     * The image's files that name the Node's Instance bridge address beside the egress proxy's (self::proxyFiles): the firewall.
     * A copy on another Node than its seed's, such as a proof copy on a CI Node, gets it for its own Node before its first start
     * (InstanceContainer::clone): the seed holds the address of the Node it was taken on (docs/reference/development-containers.md#the-seed-on-each-ci-node).
     * Every copy gets the proxy files for its own Node anyway (InstanceContainer::bootFiles).
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string}>
     */
    public static function nodeFiles(string $gateway, bool $nested): array
    {
        return [self::firewallFile($gateway, $nested)];
    }

    /** @return array{path: string, content: string, uid: int, gid: int, mode: string} */
    private static function firewallFile(string $gateway, bool $nested): array
    {
        return ['path' => '/etc/nftables.conf', 'content' => self::firewall($gateway, $nested), 'uid' => 0, 'gid' => 0, 'mode' => '0640'];
    }

    /**
     * The runtime environment for units and login shells: the last two of self::proxyFiles.
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string}>
     */
    private static function runtimeFiles(string $gateway): array
    {
        return array_slice(self::proxyFiles($gateway), 1);
    }

    /**
     * The environment of every process in a container beside its PATH: the runtime folder's and the egress proxy's.
     *
     * @return array<string, string>
     */
    public static function environment(string $gateway): array
    {
        return [...self::RuntimeEnvironment, ...InstanceEgress::environment($gateway)];
    }

    /** The files that name a Node's egress proxy, by path: apt's setting, the units' environment and the login shells'. */
    public const array ProxyPaths = ['/etc/apt/apt.conf.d/90orbit-egress', '/etc/systemd/system.conf.d/90-orbit-runtime.conf', '/etc/profile.d/90-orbit-runtime.sh'];

    /**
     * The files that name the egress proxy of the Node whose Instance bridge has `$gateway`, in the order of self::ProxyPaths: the one
     * place that renders the address (docs/reference/development-containers.md#egress-and-dns). A container takes its proxy from them,
     * so one that was copied from another Node's seed, or built from another Node's image, gets them again for its own Node.
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string}>
     */
    public static function proxyFiles(string $gateway): array
    {
        $origin = InstanceEgress::origin($gateway);

        return [
            ['path' => self::ProxyPaths[0], 'content' => "// Managed by Orbit.\nAcquire::http::Proxy \"{$origin}\";\nAcquire::https::Proxy \"{$origin}\";\n",
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => self::ProxyPaths[1], 'content' => "# Managed by Orbit.\n[Manager]\nDefaultEnvironment=".self::assignments(self::Path, $gateway)."\n",
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => self::ProxyPaths[2], 'content' => "# Managed by Orbit.\nexport ".self::assignments(self::ShellPath, $gateway)."\n",
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
        ];
    }

    private static function assignments(string $path, string $gateway): string
    {
        $environment = ['PATH' => $path, ...self::environment($gateway)];

        return implode(' ', array_map(static fn (string $name, string $value): string => "{$name}={$value}", array_keys($environment), $environment));
    }

    /**
     * The two files that let the runtime folder's headless Chrome start: the linker finds the folder's browser libraries and
     * fontconfig its fonts. Every development container gets them (self::shared), and so does each production preparation
     * container, which has no other Orbit file (docs/reference/production-containers.md#host-paths).
     *
     * @return list<array{path: string, content: string}>
     */
    public static function browser(): array
    {
        $runtime = InstanceHostIntent::RuntimeFolder.'/current';

        return [
            ['path' => '/etc/ld.so.conf.d/zz-orbit-browser.conf', 'content' => "# Managed by Orbit.\n{$runtime}/lib\n"],
            ['path' => '/etc/fonts/fonts.conf', 'content' => self::fonts("{$runtime}/fonts")],
        ];
    }

    /**
     * The files that every container needs, also one made from an older image: the converge writes them into each existing
     * container too, marked `existing` (docs/reference/development-containers.md#existing-containers). Each later process reads them
     * by itself, so nothing restarts.
     *
     * - The dynamic linker finds the runtime folder's libraries, such as a headless browser's. The name sorts after
     *   `x86_64-linux-gnu.conf`, so a system library of the same name always wins: the folder only adds what the image lacks.
     * - Fontconfig, also the copy that Chromium bundles, finds the runtime folder's fonts and maps the generic families to them.
     * - Git trusts the workspace for every user, `agent` and `www-data` alike, and only that path: both users share it by design.
     * - `agent`'s sudo grant (self::SudoGrant), root-only readable as sudo requires. A container of an older image, and a copy of an
     *   older seed, get it here; sudo reads it at each call.
     * - Root's swap file of the app account (self::AppUserSwap, swamp/ansible/files/instance-app-user.sh). A copy of an older seed
     *   gets it with its boot files, and its clone guest runs it before its Node store step.
     * - The public GitHub read token's refresher (self::GitHubToken, swamp/ansible/files/instance-github-token.py), its unit, which
     *   runs it as `agent`, and its timer, which a drop-in of `timers.target` pulls in at each boot
     *   (docs/reference/development-containers.md#github-read-token).
     *   A running container of an older image starts it at its next boot.
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string, existing: true}>
     */
    public static function shared(): array
    {
        $file = static fn (string $path, string $content): array => ['path' => $path, 'content' => $content, 'uid' => 0, 'gid' => 0,
            'mode' => '0644', 'existing' => true];

        return [
            ...array_map(static fn (array $browser): array => $file($browser['path'], $browser['content']), self::browser()),
            $file('/etc/gitconfig', "# Managed by Orbit.\n[safe]\n\tdirectory = ".InstanceHostIntent::Workspace."\n"),
            ['path' => self::SudoGrant, 'content' => "agent ALL=(ALL:ALL) NOPASSWD: ALL\n", 'uid' => 0, 'gid' => 0, 'mode' => '0440', 'existing' => true],
            [...self::appAccount(), 'uid' => 0, 'gid' => 0, 'mode' => '0755', 'existing' => true],
            // `agent` runs it, so it reaches the forwarder, which the container admits only for `agent`, and writes only its own files.
            ['path' => self::GitHubToken, 'content' => self::file('instance-github-token.py'), 'uid' => 0, 'gid' => 0, 'mode' => '0755', 'existing' => true],
            $file('/etc/systemd/system/orbit-github-token.service', "# Managed by Orbit.\n[Unit]\nDescription=Orbit public GitHub read token for Composer\n"
                ."After=network-online.target\nConditionPathExists=".self::GitHubToken."\n\n[Service]\nType=oneshot\nUser=agent\nGroup=agent\n"
                .'ExecStart=/usr/bin/python3 -I '.self::GitHubToken."\n"),
            // Soon after boot, then every 40 minutes: each token is new and lives 60 (PublicGitHubReadToken). No random delay, which would
            // also hold the first run back.
            $file('/etc/systemd/system/orbit-github-token.timer', "# Managed by Orbit.\n[Unit]\nDescription=Refresh Orbit's public GitHub read token\n\n"
                ."[Timer]\nOnBootSec=5s\nOnUnitActiveSec=40min\n"),
            // A regular file, as the shared files are: a `.wants` entry would have to be a link.
            $file('/etc/systemd/system/timers.target.d/90-orbit-github-token.conf', "# Managed by Orbit.\n[Unit]\nWants=orbit-github-token.timer\n"),
        ];
    }

    private static function file(string $name): string
    {
        $content = file_get_contents(base_path('../../swamp/ansible/files/'.$name));

        return $content === false ? throw new \LogicException("The file {$name} is missing.") : $content;
    }

    /**
     * Chromium's trust of the Orbit root CA (docs/reference/development-containers.md#trust). Chromium on Linux takes local roots only
     * from the user's NSS store, `~/.pki/nssdb`, never from `/etc/ssl/certs`. So `agent`'s store names the runtime folder's p11-kit
     * trust module, which reads the system bundle that already holds the root; NSS makes its own databases at first use. `entry` is
     * the module's block in `pkcs11.txt`. The image, a clone and the converge write a missing store with only that block, and append
     * it to a store that lacks it; nothing else in the file changes. The module needs the container's `library` at exactly `version`,
     * the recipe part's version, so a new pin also names a new image, which the build checks again.
     *
     * @return array{home: string, directories: list<string>, path: string, entry: string, uid: int, gid: int, mode: string, directory_mode: string,
     *     library: string, version: string}
     */
    public static function browserTrust(): array
    {
        $home = '/home/agent';
        $module = app(CurrentRecipe::class)->currentRecipe()->instances?->trustModule()
            ?? throw new \LogicException('The recipe holds no shared Instance folders.');
        $library = $module->trustModule['library'] ?? throw new \LogicException('The trust module part names no library.');

        return ['home' => $home, 'directories' => ["{$home}/.pki", "{$home}/.pki/nssdb"], 'path' => "{$home}/.pki/nssdb/pkcs11.txt",
            'entry' => 'library='.InstanceHostIntent::RuntimeFolder.'/current/'.InstanceHostIntent::TrustModule."\nname=Orbit system trust\n\n",
            'uid' => InstanceHostIntent::AgentUid, 'gid' => InstanceHostIntent::AgentUid, 'mode' => '0600', 'directory_mode' => '0700',
            'library' => $library, 'version' => $module->version];
    }

    /**
     * Root's swap file of the app account as a container intent carries it: every Ansible path writes it from here when the container
     * lacks it or holds another version, then runs it, so no path waits for a Node converge. The boot files carry the same content.
     *
     * @return array{path: string, content: string}
     */
    public static function appAccount(): array
    {
        return ['path' => self::AppUserSwap, 'content' => self::appUserSwap()];
    }

    private static function appUserSwap(): string
    {
        return str_replace('@nested-app-guard@', self::NestedAppGuard, self::file('instance-app-user.sh'));
    }

    private static function fonts(string $folder): string
    {
        return <<<XML
            <?xml version="1.0"?>
            <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
            <!-- Managed by Orbit. -->
            <fontconfig>
              <dir>{$folder}</dir>
              <cachedir prefix="xdg">fontconfig</cachedir>
              <alias><family>sans-serif</family><prefer><family>DejaVu Sans</family><family>Noto Color Emoji</family></prefer></alias>
              <alias><family>serif</family><prefer><family>DejaVu Serif</family><family>Noto Color Emoji</family></prefer></alias>
              <alias><family>monospace</family><prefer><family>DejaVu Sans Mono</family><family>Noto Color Emoji</family></prefer></alias>
              <alias><family>emoji</family><prefer><family>Noto Color Emoji</family></prefer></alias>
              <alias binding="same"><family>Arial</family><accept><family>Liberation Sans</family></accept></alias>
              <alias binding="same"><family>Helvetica</family><accept><family>Liberation Sans</family></accept></alias>
              <alias binding="same"><family>Times New Roman</family><accept><family>Liberation Serif</family></accept></alias>
              <alias binding="same"><family>Courier New</family><accept><family>Liberation Mono</family></accept></alias>
            </fontconfig>

            XML;
    }

    /**
     * The normal image keeps the stock `www-data` (uid and gid 33) as the app account and gives the workspace to `agent` and that group.
     * The nested-fleet image keeps `orbit` (uid 1000) and `work` (gid 2760) for its inner fleet, which the ID map puts on those numbers
     * over the shared checkout. `agent` is in `www-data` there too, and `www-data` is in `work`, so the app opens the workspace
     * (ADR 0268, second amendment).
     */
    private static function prepare(bool $nested): string
    {
        $agent = InstanceHostIntent::AgentUid;
        $orbit = InstanceHostIntent::OrbitUid;
        $work = InstanceHostIntent::WorkGid;
        $workspace = InstanceHostIntent::Workspace;
        $vite = self::RuntimeEnvironment['VP_HOME'];
        $sharedVite = InstanceHostIntent::RuntimeFolder.'/current/vite-plus-home';
        $group = $nested ? 'work' : InstanceHostIntent::AppUser;
        $accounts = $nested ? <<<SH
            groupadd --gid {$orbit} orbit
            useradd --uid {$orbit} --gid orbit --create-home --shell /bin/bash orbit
            groupadd --gid {$work} work
            usermod --append --groups work agent
            usermod --append --groups work orbit
            usermod --append --groups work www-data
            passwd --lock orbit
            chmod 0750 /home/orbit

            SH : '';
        $home = InstanceHostIntent::AppHome;

        return <<<SH
            set -eu
            touch /etc/cloud/cloud-init.disabled
            if id ubuntu >/dev/null 2>&1; then userdel --remove ubuntu; fi
            if getent group lxd >/dev/null 2>&1; then groupdel lxd; fi
            groupadd --gid {$agent} agent
            useradd --uid {$agent} --gid agent --create-home --shell /bin/bash agent
            {$accounts}usermod --append --groups www-data agent
            install -d -o www-data -g www-data -m 0750 {$home}
            passwd --lock agent
            chmod 0700 /home/agent
            install -d -o agent -g agent -m 0700 /home/agent/.codex /home/agent/.config /home/agent/.config/orbit
            find /etc/sudoers.d -mindepth 1 ! -name README -delete
            install -d -o root -g root -m 0755 /etc/orbit
            install -d -o agent -g {$group} -m 2770 {$workspace}
            setfacl -m g:{$group}:rwX -m d:u::rwX,d:g::rwX,d:g:{$group}:rwX,d:o::--- {$workspace}
            install -d -o agent -g {$group} -m 2770 {$vite}
            setfacl -m g:{$group}:rwX -m d:u::rwX,d:g::rwX,d:g:{$group}:rwX,d:o::--- {$vite}
            install -d -o agent -g {$group} -m 2770 {$vite}/cache
            for part in bin js_runtime node_modules recipe config.json; do
                ln -s {$sharedVite}/\$part {$vite}/\$part
            done
            echo 'proc /proc proc defaults,hidepid=invisible 0 0' >> /etc/fstab

            SH;
    }

    /**
     * The nested-fleet variant's own files: the inner Incus maps root's range and the outer `orbit` into its containers, Docker in
     * them reads the AppArmor marker. Its user namespaces stay on, so it has no limit file.
     *
     * Two unit drop-ins. The inner Incus wants `network-online.target`, so each start after the first waits for it. Netplan's wait
     * asks for a DNS server on eth0, which the container never gets (self::egress), so it would hold the boot for its full 120 s;
     * this wait asks only that eth0 has a route, and gives up after 30 s. The wait stays, unlike a mask, so the inner Incus still
     * starts after eth0 has its address. Its name sorts after netplan's `10-netplan.conf`, so its `ExecStart` wins. And a stop of
     * nftables removes only Orbit's own table: the stock unit's `flush ruleset` would also remove the inner Incus's tables.
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string}>
     */
    private static function nestedFiles(): array
    {
        // The inner Incus does not read these files: the image has no newuidmap, so it takes its range from its own map, 1,000,000 up to
        // the outer size (development-containers.md#the-id-map-size). They stay as built, so the image keeps its alias.
        $ids = "root:1000000:100000000\nroot:".InstanceHostIntent::OrbitUid.":1\n";

        return [
            ['path' => '/etc/subuid', 'content' => $ids, 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => '/etc/subgid', 'content' => $ids, 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => '/etc/orbit/apparmor-off', 'content' => "N\n", 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => self::NestedWaitOnline, 'content' => "# Managed by Orbit.\n[Service]\nExecStart=\nExecStart=/usr/lib/systemd/systemd-networkd-wait-online --interface=eth0:routable --timeout=30\n",
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => '/etc/systemd/system/nftables.service.d/90-orbit-own-table.conf', 'content' => "# Managed by Orbit.\n[Service]\nExecStop=\nExecStop=/usr/sbin/nft destroy table inet orbit_agent_guard\n",
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
        ];
    }

    /**
     * Only `agent` reaches the model forwarder, and only root and `agent` reach T3's port; others get a reset. In the nested-fleet
     * variant the first rule also drops the traffic of `www-data` and of uid 1000 outside the inner guests to the inner fleet's networks, and the file replaces only its own table:
     * a `flush ruleset` there would also remove the inner Incus's tables (its bridge NAT and ACLs) at each reload.
     */
    public static function firewall(string $gateway, bool $nested = false): string
    {
        $agent = InstanceHostIntent::AgentUid;
        $forwarder = InstanceHostIntent::ModelForwarderPort;
        $t3 = InstanceHostIntent::T3Port;
        $reset = $nested ? 'destroy table inet orbit_agent_guard' : 'flush ruleset';
        $guard = $nested ? "\n        ".self::NestedAppGuard : '';

        return <<<NFT
            #!/usr/sbin/nft -f
            # Managed by Orbit.
            {$reset}
            table inet orbit_agent_guard {
                chain output {
                    type filter hook output priority 0; policy accept;{$guard}
                    ip daddr {$gateway} tcp dport {$forwarder} meta skuid != {$agent} reject with tcp reset
                    tcp dport {$t3} meta skuid != { 0, {$agent} } reject with tcp reset
                }
            }

            NFT;
    }

    /**
     * The egress model inside a container (docs/reference/development-containers.md#egress-and-dns), beyond the environment: apt reads
     * its own proxy setting. The network takes no DNS server from DHCP and the resolver has no fallback, so a name lookup fails at once
     * instead of waiting for a server the Node does not answer for.
     *
     * @return list<array{path: string, content: string, uid: int, gid: int, mode: string}>
     */
    private static function egress(string $gateway): array
    {
        $file = static fn (string $path, string $content, string $mode = '0644', string $comment = '#'): array => ['path' => $path,
            'content' => $comment." Managed by Orbit.\n".$content, 'uid' => 0, 'gid' => 0, 'mode' => $mode];

        return [
            self::proxyFiles($gateway)[0],
            $file('/etc/netplan/90-orbit-no-dns.yaml', "network:\n  version: 2\n  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp4-overrides:\n        use-dns: false\n        use-domains: false\n", '0600'),
            $file('/etc/systemd/resolved.conf.d/90-orbit-no-dns.conf', "[Resolve]\nDNS=\nFallbackDNS=\n"),
        ];
    }

    /** T3 runs as `agent` from the agent folder, and only in an Instance the create flow has named; the default Instance has none. */
    public static function t3Unit(): string
    {
        $agentBin = InstanceHostIntent::AgentFolder.'/current/agent/bin';
        $runtimeBin = InstanceHostIntent::RuntimeFolder.'/current/bin';
        // A container's drop-in names its own server (ContainerServer::dropIn); the image's unit starts T3.
        $serve = ContainerServer::T3->serve();

        return <<<UNIT
            # Managed by Orbit.
            [Unit]
            Description=T3 server
            After=network-online.target nftables.service
            Requires=nftables.service
            ConditionPathExists=/etc/orbit/instance

            [Service]
            Type=simple
            User=agent
            Group=agent
            UMask=0007
            WorkingDirectory=/home/agent
            Environment=HOME=/home/agent
            Environment=PATH={$agentBin}:{$runtimeBin}:/usr/local/bin:/usr/bin:/bin
            Environment=DISABLE_AUTOUPDATER=1
            EnvironmentFile=/home/agent/.config/orbit/model.env
            ExecStart={$serve}
            Restart=always
            RestartSec=2

            [Install]
            WantedBy=multi-user.target

            UNIT;
    }
}
