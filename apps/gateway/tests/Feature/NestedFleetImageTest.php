<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceImage;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\InstancePool;

uses(LazilyRefreshDatabase::class);

function nestedImageHost(bool $switch): Node
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'shark', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.11', 'public_ssh_host' => '10.44.0.11', 'user' => 'orbit',
        'settings' => $switch ? ['nested_fleet' => true] : [],
    ]));
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    InstancePool::give($node);
    app(InstanceHostIntent::class)->prepare($node);

    return $node->refresh();
}

/** @return array{line: string, packages: list<array{name: string, sha256: string, urls: list<string>}>} */
function nestedImageIncus(): array
{
    return app(CurrentRecipe::class)->currentRecipe()->incus('amd64') ?? throw new RuntimeException('The recipe holds no Incus packages.');
}

it('pins the normal image definition and its complete digest', function (): void {
    $normal = InstanceImage::for('10.253.0.1');

    // The app-account script belongs to both definitions. Its repair of an older nested firewall's global reset changes both
    // aliases, including the normal image's, from orbit-instance-89a1010b15e0 and orbit-instance-nested-2321a5d7292b.
    // The release must announce both new aliases; only an approved Node converge builds them. `bind9-dnsutils` (dig) changed them
    // again from orbit-instance-0139a556d054 and orbit-instance-nested-0ef94d86a37f. The GitHub read token's refresher changed them from
    // orbit-instance-eb38ba07f824 and orbit-instance-nested-44da5f4b694f, and its stand-down on a linked auth.json changed them from
    // orbit-instance-e5c0db9c1824 and orbit-instance-nested-365c1d35964a. The C toolchain that the pinned Rust links with
    // (`gcc`, `libc6-dev`, `binutils`) changed them from orbit-instance-25768013a3b6 and orbit-instance-nested-b2927fc86ebb.
    // Marking the three egress proxy files `existing` changed the definition's hash, not the alias: the mark is added after the alias.
    expect($normal['alias'])->toBe('orbit-instance-fcfbc5a76cb2')
        ->and(hash('sha256', json_encode($normal, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)))
        ->toBe('a1ee5261583453abe7bfb9d18fb1742a944e7a234bc7a40d625be221befa6976');
});

it('names the runtime folder\'s trust module in agent\'s NSS store of both images, so Chromium trusts the Orbit root CA', function (): void {
    $normal = InstanceImage::for('10.253.0.1');
    $nested = InstanceImage::for('10.253.0.1', nestedImageIncus());

    // docs/reference/development-containers.md#trust: Chromium on Linux takes local roots only from ~/.pki/nssdb. The entry names the
    // module by its path under the runtime folder's `current`; NSS makes its own databases at first use.
    expect($normal['browser_trust'])->toBe([
        'home' => '/home/agent', 'directories' => ['/home/agent/.pki', '/home/agent/.pki/nssdb'], 'path' => '/home/agent/.pki/nssdb/pkcs11.txt',
        'entry' => "library=/opt/orbit-runtime/current/pkcs11/p11-kit-trust.so\nname=Orbit system trust\n\n",
        'uid' => 2750, 'gid' => 2750, 'mode' => '0600', 'directory_mode' => '0700', 'library' => 'libp11-kit0', 'version' => '0.26.2-2',
    ])
        ->and($normal['browser_trust']['entry'])->toStartWith('library='.InstanceHostIntent::RuntimeFolder.'/current/'.InstanceHostIntent::TrustModule."\n")
        ->and($nested['browser_trust'])->toBe($normal['browser_trust'])
        // The store is part of the definition, so an image without it gets a new name and is built again.
        ->and(InstanceImage::for('10.253.0.1')['alias'])->toBe($normal['alias']);

    // The module's version is the recipe part's, inside the definition that names the image: a new pin names a new image, which
    // the build checks again.
    $part = app(CurrentRecipe::class)->currentRecipe()->instances?->trustModule();
    expect($normal['browser_trust']['version'])->toBe($part?->version)
        ->and($normal['browser_trust']['library'])->toBe($part?->trustModule['library'] ?? null);
});

it('pins the nested image definition for a planned Node converge', function (): void {
    // The script repair is also in the nested image. This pins the definition a later approved Node converge must build.
    expect(InstanceImage::for('10.253.0.1', nestedImageIncus())['alias'])->toBe('orbit-instance-nested-c115dd0715e6');
});

it('gives a Node without the switch the same host intent members as before, and a switched-on Node only the nested image more', function (): void {
    $host = nestedImageHost(false);
    $off = app(InstanceHostIntent::class)->for($host);
    $host->update(['settings' => ['nested_fleet' => true]]);
    $on = app(InstanceHostIntent::class)->for($host->refresh());

    expect(array_keys($off))->toBe(['project', 'network', 'nic_acl', 'pool', 'cidr', 'address', 'build_address', 'dhcp_range', 'stock',
        'forwarder_port', 'ingress', 'bridge_admitted_at', 'bridge_endpoints', 'egress', 'ids', 'incus', 'image', 'folders',
        // `machine_names` names each container's presented machine name for the converge's files (InstanceMachineName::forNode).
        'machine_names',
        // `t3_files` holds each T3 container's unit drop-ins, which the converge rewrites when their text changed.
        't3_files',
        // `own_site` holds the bridge ACL rows and UFW rules of the own-site path (docs/reference/development-containers.md).
        'dev_ports', 'own_site', 'profile_config'])
        ->and($off['image'])->toBe(InstanceImage::for('10.253.0.1'))
        ->and($on['nested'])->toBe(['project' => 'orbit-instances-nested', 'image' => InstanceImage::for('10.253.0.1', nestedImageIncus())])
        // The hosting change adds the two spare ID maps of a switched-on Node; everything else is the same.
        ->and($on['ids'] - $off['ids'])->toBe(2 * InstanceHostIntent::TaskPlaceIds)
        ->and(array_diff_key($on, ['nested' => true, 'ids' => true, 'bridge_admitted_at' => true, 'dev_ports' => true]))
        ->toBe(array_diff_key($off, ['ids' => true, 'bridge_admitted_at' => true, 'dev_ports' => true]));
});

it('builds the nested-fleet variant with the pinned inner Incus, agent authority, user namespaces and the orbit guard', function (): void {
    $incus = nestedImageIncus();
    $normal = InstanceImage::for('10.253.0.1');
    $nested = InstanceImage::for('10.253.0.1', $incus);
    $files = array_column($nested['files'], null, 'path');

    expect($nested['alias'])->toStartWith('orbit-instance-nested-')->toHaveLength(strlen('orbit-instance-nested-') + 12)
        ->and($nested['packages'])->toBe(['acl', 'git', 'nftables', 'sudo', 'bind9-dnsutils', 'gcc', 'libc6-dev', 'binutils', 'wireguard-tools', 'sqlite3', 'zstd', 'btrfs-progs'])
        ->and(array_column($nested['incus'], 'name'))->toBe(['incus-base', 'incus-client'])
        ->and($nested['incus'])->toBe(array_values(array_filter($incus['packages'], fn (array $package): bool => $package['name'] !== 'incus')))
        // The inner fleet keeps `orbit` (1000) and `work` (2760), which the ID map gives its guests' `orbit`; `agent` is in both groups.
        ->and($nested['prepare'])->toContain("groupadd --gid 1000 orbit\nuseradd --uid 1000 --gid orbit --create-home --shell /bin/bash orbit\n",
            "groupadd --gid 2760 work\nusermod --append --groups work agent\n", "usermod --append --groups www-data agent\n",
            // The app account `www-data` opens the workspace through `work` there.
            "usermod --append --groups work www-data\n",
            'setfacl -m g:work:rwX -m d:u::rwX,d:g::rwX,d:g:work:rwX,d:o::--- /srv/workspace', "usermod --append --groups incus-admin agent\n")
        ->and($files)->not->toHaveKey('/etc/sysctl.d/90-orbit-no-userns.conf')
        ->and($files['/etc/subuid'])->toBe(['path' => '/etc/subuid', 'content' => "root:1000000:100000000\nroot:1000:1\n", 'uid' => 0, 'gid' => 0, 'mode' => '0644'])
        ->and($files['/etc/subgid']['content'])->toBe("root:1000000:100000000\nroot:1000:1\n")
        ->and($files['/etc/orbit/apparmor-off']['content'])->toBe("N\n")
        // One grant for both images (ADR 0268, amendment): the nested image's is the normal image's shared file.
        ->and($files[InstanceImage::SudoGrant])->toBe(array_column($normal['files'], null, 'path')[InstanceImage::SudoGrant])
        // The network wait asks only for a route on eth0: the DNS that netplan's wait asks for never comes, and held each start for 120 s.
        ->and($files[InstanceImage::NestedWaitOnline]['content'])
        ->toBe("# Managed by Orbit.\n[Service]\nExecStart=\nExecStart=/usr/lib/systemd/systemd-networkd-wait-online --interface=eth0:routable --timeout=30\n")
        // It sorts after netplan's drop-in, so its ExecStart replaces netplan's.
        ->and(strcmp(basename(InstanceImage::NestedWaitOnline), '10-netplan.conf'))->toBeGreaterThan(0)
        // A stop of nftables leaves the inner Incus's tables alone.
        ->and($files['/etc/systemd/system/nftables.service.d/90-orbit-own-table.conf']['content'])
        ->toBe("# Managed by Orbit.\n[Service]\nExecStop=\nExecStop=/usr/sbin/nft destroy table inet orbit_agent_guard\n")
        // Every other file and step is the normal image's.
        ->and(array_values(array_diff_key($files, array_flip(['/etc/nftables.conf', '/etc/subuid', '/etc/subgid', '/etc/orbit/apparmor-off',
            InstanceImage::NestedWaitOnline, '/etc/systemd/system/nftables.service.d/90-orbit-own-table.conf']))))
        ->toBe(array_values(array_filter($normal['files'], fn (array $file): bool => ! in_array($file['path'], ['/etc/nftables.conf', '/etc/sysctl.d/90-orbit-no-userns.conf'], true))))
        ->and($nested['finish'])->toBe($normal['finish']);

    $rules = array_map('trim', explode("\n", $files['/etc/nftables.conf']['content']));
    $normalRules = array_map('trim', explode("\n", InstanceImage::firewall('10.253.0.1')));
    $policy = array_search('type filter hook output priority 0; policy accept;', $rules, true);
    expect($rules[$policy + 1])->toBe('ip daddr { 10.45.0.0/24, 10.232.2.0/24 } meta skuid { 33, 1000 } drop')
        // The file replaces only Orbit's own table; the normal image keeps its flush of the whole rule set.
        ->and($rules)->toContain('destroy table inet orbit_agent_guard')->not->toContain('flush ruleset')
        ->and(array_values(array_diff($rules, [$rules[$policy + 1], 'destroy table inet orbit_agent_guard'])))->toBe(array_values(array_diff($normalRules, ['flush ruleset'])))
        ->and($normalRules)->toContain('flush ruleset')
        ->and(implode("\n", $normalRules))->not->toContain('10.45.0.0/24');

    $changed = $incus;
    $changed['packages'][1]['sha256'] = str_repeat('b', 64);
    $mirrored = $incus;
    $mirrored['packages'][1]['urls'] = ['https://mirror.example.test/incus-base.deb'];
    expect(InstanceImage::for('10.253.0.1', $changed)['alias'])->not->toBe($nested['alias'])
        // Another download URL for the same digest is the same image, so a hand build and the converge agree on the alias.
        ->and(InstanceImage::for('10.253.0.1', $mirrored)['alias'])->toBe($nested['alias']);
});
