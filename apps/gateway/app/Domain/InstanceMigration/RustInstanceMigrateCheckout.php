<?php

declare(strict_types=1);

namespace App\Domain\InstanceMigration;

use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\RustInstanceTransferPublication;
use App\Domain\Routes\RouteExecutionProof;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Operation;
use App\Support\ValidatedData;
use RuntimeException;

/** Builds image and archive phases for a default Instance's local checkout migration. */
final class RustInstanceMigrateCheckout
{
    /**
     * The private Route stays on its current Node and keeps its certificate.
     *
     * @return array<string,array<string,array<string,mixed>>>
     */
    public static function publication(Operation $operation, string $address, string $domain, string $before, string $after): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $container = ValidatedData::object($operation->input['container']);
        $project = ValidatedData::string($container['project']);
        $guest = ValidatedData::string($container['name']);
        if ($before === '' || $before === $after || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || filter_var($domain, FILTER_VALIDATE_DOMAIN, FILTER_FLAG_HOSTNAME) === false) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }
        $retirement = 'retire-host-checkout';
        $caddy = RustInstanceTransferPublication::caddySteps([$node => ['before' => $before, 'after' => $after]], $retirement);
        unset($caddy['forward'][$retirement]);

        return [
            'preflight' => $caddy['preflight'],
            'forward' => [
                ...$caddy['forward'],
                'probe-migrated-route' => ['node' => $node, 'action' => 'http.probe', 'transfer' => 'destination-probe',
                    'input' => ['url' => "https://{$domain}/", 'budget_ms' => 3_000, 'ca' => InstanceHostIntent::TrustFile,
                        'resolve' => "{$domain}:443:{$address}", 'headers' => [['name' => RuntimeHibernation::ProbeHeader, 'value' => '1']]],
                    'expect' => ['status' => 'applied', 'changes' => 0]],
            ],
            'restore_route' => [
                ...$caddy['reverse'],
                "verify-restored-caddy-{$node}" => ['node' => $node, 'action' => 'file.read',
                    'input' => ['path' => '/etc/caddy/Caddyfile', 'link_revision' => true],
                    'expect' => ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $before)],
                    'cleanup_after' => "restore-caddy-{$node}", 'before_cutover' => $retirement],
            ],
            'restore_guest' => [
                'authorize-migration-guest-removal' => ['node' => $node, 'action' => 'incus.instance.read', 'migrate' => 'guest-owned',
                    'input' => ['project' => $project, 'name' => $guest, 'timeout_seconds' => 10],
                    'expect' => ['state' => 'present'], 'identity' => "checkout-migration-{$operation->id}",
                    'cleanup_after' => 'launch-fresh-guest', 'before_cutover' => $retirement, 'requires_route_restore' => true],
                'remove-migration-guest' => ['node' => $node, 'action' => 'incus.instance.ensure',
                    'input' => ['project' => $project, 'name' => $guest, 'state' => 'absent', 'force' => true, 'timeout_seconds' => 120],
                    'cleanup_after' => 'authorize-migration-guest-removal', 'before_cutover' => $retirement],
                'verify-migration-guest-removed' => ['node' => $node, 'action' => 'incus.instance.read',
                    'input' => ['project' => $project, 'name' => $guest, 'timeout_seconds' => 10],
                    'expect' => ['state' => 'absent'], 'cleanup_after' => 'remove-migration-guest', 'before_cutover' => $retirement],
                'release-migration-acl' => ['node' => $node, 'action' => 'incus.acl.ensure',
                    'input' => ['project' => 'default', 'name' => ValidatedData::string($container['acl']), 'state' => 'absent', 'timeout_ms' => 30_000],
                    'cleanup_after' => 'verify-migration-guest-removed', 'before_cutover' => $retirement],
                'verify-migration-restored' => ['node' => 0, 'target' => 'gateway', 'action' => 'instance.migrate.restore.confirm',
                    'input' => (object) [], 'cleanup_after' => 'release-migration-acl', 'before_cutover' => $retirement],
            ],
        ];
    }

    /**
     * The caller orders this after guest preparation and checkout verification, and
     * keeps the host Process stopped until the guest's snapshot and readiness are proved.
     *
     * @return array<string,array<string,array<string,mixed>>>
     */
    public static function workload(Operation $operation): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $migrate = ValidatedData::object($operation->input['migrate']);
        $container = ValidatedData::object($operation->input['container']);
        $project = ValidatedData::string($container['project']);
        $guest = ValidatedData::string($container['name']);
        $source = RouteExecutionProof::objects($migrate['processes']);
        $destination = RouteExecutionProof::objects($container['processes']);
        if (count($source) !== 1 || count($destination) !== 1 || isset($container['inner_volume'])
            || $source[0]['name'] !== $destination[0]['name'] || $source[0]['desired'] !== 'running'
            || $destination[0]['desired'] !== 'running' || $destination[0]['environment'] !== null) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }
        $unit = ValidatedData::string($source[0]['name']);
        if (preg_match('/\Aorbit-process-[a-z0-9.-]+\.service\z/D', $unit) !== 1
            || $source[0]['path'] !== '/etc/systemd/system/'.$unit) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }
        $at = ['instance' => ['project' => $project, 'name' => $guest]];
        $control = static fn (string $name, bool $running, bool $enabled, array $where = []): array => [
            'node' => $node, 'action' => 'systemd.unit.ensure',
            'input' => ['unit' => $name, 'enabled' => $enabled, 'state' => $running ? 'running' : 'stopped',
                'budget_ms' => 20_000, 'strict' => true, ...($running ? [] : ['final_stop' => true]), ...$where],
        ];
        $read = static fn (string $name, array $where = []): array => [
            'node' => $node, 'action' => 'systemd.unit.read', 'expect' => ['load_state' => 'loaded', 'active_state' => 'active'],
            'input' => ['unit' => $name, 'budget_ms' => 20_000, ...$where],
        ];
        $stability = static fn (string $name, array $where = []): array => UnitStability::first(
            ['unit' => $name, 'budget_ms' => 20_000, ...$where], ['node' => $node]);
        $stable = static fn (string $first, string $name, array $where = []): array => UnitStability::second(
            $first, ['unit' => $name, 'budget_ms' => 20_000, ...$where], ['node' => $node]);
        $guestInput = ['at' => $at];
        $write = static fn (string $path, string $bytes): array => ['node' => $node, 'action' => 'file.ensure',
            'input' => ['state' => 'file', 'path' => $path, 'at' => $at, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644'],
                'content' => ['blob' => ['base64' => base64_encode($bytes)]]]];
        $web = $container['web_config'] ?? null;
        $webUnits = RouteExecutionProof::objects($container['units'] ?? []);
        $webName = '';
        $webSteps = [];
        if ($web !== null) {
            $config = ValidatedData::object($web);
            if (count($webUnits) !== 1 || $webUnits[0]['name'] !== InstanceContainer::FrankenPhpUnit
                || $config['path'] !== InstanceContainer::FrankenPhpConfig) {
                throw new RuntimeException('instance.migrate_checkout_binding_invalid');
            }
            $webName = InstanceContainer::FrankenPhpUnit;
            $webSteps = [
                'write-migrated-guest-web-config' => $write(InstanceContainer::FrankenPhpConfig, ValidatedData::string($config['content'])),
                'write-migrated-guest-web-unit' => $write('/etc/systemd/system/'.$webName, ValidatedData::string($webUnits[0]['content'])),
                'start-migrated-guest-web' => $control($webName, true, true, $guestInput),
                'read-migrated-guest-web' => $read($webName, $guestInput),
            ];
        } elseif ($webUnits !== []) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }

        return [
            'preflight' => [
                'read-migration-host-process' => $read($unit),
                'read-migration-host-unit-file' => ['node' => $node, 'action' => 'file.read', 'migrate' => 'seed-material',
                    'input' => ['path' => $source[0]['path']], 'expect' => ['state' => 'present', 'type' => 'file']],
            ],
            'quiesce' => ['stop-migration-host-process' => $control($unit, false, true)],
            'guest' => [
                ...$webSteps,
                'write-migrated-guest-process' => $write($source[0]['path'], ValidatedData::string($destination[0]['content'])),
                'start-migrated-guest-process' => $control($unit, true, true, $guestInput),
                'read-migrated-guest-process' => $read($unit, $guestInput),
            ],
            'seed' => [
                ...($webName === '' ? [] : ['stop-web-for-first-seed' => $control($webName, false, true, $guestInput)]),
                'stop-process-for-first-seed' => $control($unit, false, true, $guestInput),
                'create-first-seed' => ['node' => $node, 'action' => 'incus.snapshot.ensure', 'migrate' => 'seed-create',
                    'input' => ['project' => $project, 'instance' => $guest, 'state' => 'present', 'stateful' => false, 'timeout_ms' => 120_000]],
                'read-first-seed' => ['node' => $node, 'action' => 'incus.instance.read', 'migrate' => 'seed-read',
                    'input' => ['project' => $project, 'name' => $guest, 'timeout_seconds' => 10]],
                ...($webName === '' ? [] : ['restart-web-after-first-seed' => $control($webName, true, true, $guestInput)]),
                'restart-process-after-first-seed' => $control($unit, true, true, $guestInput),
                'verify-migrated-guest-process' => $read($unit, $guestInput),
                // A unit that crash-loops reads `active` right after its restart: each restarted unit must keep its restart
                // count for UnitStability::DelayMs.
                ...($webName === '' ? [] : ['read-migrated-guest-web-restarts' => $stability($webName, $guestInput)]),
                'read-migrated-guest-process-restarts' => $stability($unit, $guestInput),
                ...($webName === '' ? [] : ['verify-migrated-guest-web-stable' => $stable('read-migrated-guest-web-restarts', $webName, $guestInput)]),
                'verify-migrated-guest-process-stable' => $stable('read-migrated-guest-process-restarts', $unit, $guestInput),
            ],
            'recovery' => [
                'restart-migration-host-process' => [...$control($unit, true, true), 'cleanup_after' => 'stop-migration-host-process',
                    'before_cutover' => 'retire-host-checkout', 'requires_route_restore' => true],
                'verify-restored-host-process' => [...$read($unit), 'cleanup_after' => 'restart-migration-host-process',
                    'before_cutover' => 'retire-host-checkout'],
                'read-restored-host-process-restarts' => [...$stability($unit), 'cleanup_after' => 'restart-migration-host-process',
                    'before_cutover' => 'retire-host-checkout'],
                'verify-restored-host-process-stable' => [...$stable('read-restored-host-process-restarts', $unit),
                    'cleanup_after' => 'read-restored-host-process-restarts', 'before_cutover' => 'retire-host-checkout'],
            ],
            'retire' => [
                'disable-retired-host-process' => $control($unit, false, false),
                'remove-retired-host-unit' => ['node' => $node, 'action' => 'file.delete_if_digest', 'migrate' => 'retire-unit',
                    'input' => ['path' => $source[0]['path']]],
                'reload-retired-host-manager' => ['node' => $node, 'action' => 'systemd.manager.ensure',
                    'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => 20_000]],
            ],
        ];
    }

    /**
     * The caller orders archive and extraction after quiescence. It orders retirement after
     * the destination's readiness, the first seed, and forward publication.
     *
     * @return array<string,array<string,array<string,mixed>>>
     */
    public static function phases(Operation $operation, string $retained, bool $btrfs, int $uid, int $gid, int $hostUid, int $hostGid): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $migrate = ValidatedData::object($operation->input['migrate']);
        $container = ValidatedData::object($operation->input['container']);
        $source = ValidatedData::string($migrate['checkout']);
        $destination = ValidatedData::string($container['workspace']);
        $image = ValidatedData::string($container['image']);
        $project = ValidatedData::string($container['project']);
        $name = ValidatedData::string($container['name']);
        $retire = RouteExecutionProof::objects($migrate['retire']);
        if (($migrate['default'] ?? null) !== true || count($retire) !== 1 || $retire[0]['path'] !== $source
            || dirname($retained) !== dirname($source) || $source === $retained || min($uid, $gid, $hostUid, $hostGid) <= 0) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }
        $stage = "/var/tmp/instance-migrate-{$operation->id}";
        $archive = $stage.'/checkout.tar';
        $at = ['instance' => ['project' => $project, 'name' => $name]];
        $branch = ValidatedData::string($migrate['branch']);
        $config = ValidatedData::object($container['config']);
        unset($config['security.idmap.isolated']);
        $acl = ValidatedData::string($container['acl']);
        $rules = ValidatedData::object($container['acl_rules']);

        return [
            'prepare' => [
                'read-local-image' => ['node' => $node, 'action' => 'incus.image.read', 'migrate' => 'image',
                    'input' => ['project' => $project, 'alias' => $image, 'timeout_ms' => 5_000]],
                'read-host-checkout' => ['node' => $node, 'action' => 'archive.checkout.read', 'migrate' => 'checkout',
                    'input' => ['source' => $source]],
                'require-vacant-migration-guest' => ['node' => $node, 'action' => 'incus.instance.read',
                    'input' => ['project' => $project, 'name' => $name, 'timeout_seconds' => 10], 'expect' => ['state' => 'absent']],
                'require-vacant-migration-acl' => ['node' => $node, 'action' => 'incus.acl.read',
                    'input' => ['project' => 'default', 'name' => $acl, 'timeout_ms' => 5_000], 'expect' => ['state' => 'absent']],
                'admit-guest-network' => ['node' => $node, 'action' => 'incus.acl.ensure',
                    'input' => ['project' => 'default', 'name' => $acl, 'state' => 'present', 'timeout_ms' => 60_000,
                        'description' => $rules['description'], 'ingress' => $rules['ingress'], 'egress' => $rules['egress']]],
                'launch-fresh-guest' => ['node' => $node, 'action' => 'incus.instance.launch', 'migrate' => 'launch', 'image_alias' => $image,
                    'input' => ['project' => $project, 'name' => $name, 'profiles' => ['default'], 'timeout_ms' => 180_000,
                        'identity' => "checkout-migration-{$operation->id}", 'config' => $config,
                        'root' => ['device' => 'root', 'pool' => ValidatedData::string($container['root_disk_pool']),
                            'size' => $btrfs ? null : ValidatedData::string($container['root_disk_size'])],
                        'nic' => ['device' => 'eth0', 'network' => ValidatedData::string($container['network']), 'address' => ValidatedData::string($container['address']),
                            'acls' => [ValidatedData::string($container['nic_acl']), $acl]]]],
            ],
            'boot' => [
                'start-migration-guest' => ['node' => $node, 'action' => 'incus.instance.ensure',
                    'input' => ['project' => $project, 'name' => $name, 'state' => 'running', 'timeout_seconds' => 120]],
                'read-migration-guest' => ['node' => $node, 'action' => 'incus.instance.read',
                    'input' => ['project' => $project, 'name' => $name, 'ready' => true, 'timeout_seconds' => 3],
                    'expect' => ['state' => 'present', 'status' => 'Running']],
            ],
            'archive' => [
                'read-host-git' => ['node' => $node, 'action' => 'git.worktree.read', 'migrate' => 'source-git', 'branch' => $branch,
                    'input' => ['worktree' => $source, 'user' => ['uid' => $hostUid, 'gid' => $hostGid], 'budget_ms' => 3_000]],
                'stage-checkout-archive' => ['node' => $node, 'action' => 'directory.create.private', 'migrate' => 'stage',
                    'input' => ['path' => $stage]],
                'pack-host-checkout' => ['node' => $node, 'action' => 'archive.pack', 'migrate' => 'pack', 'budget_ms' => 600_000,
                    'input' => ['source' => $source, 'archive' => $archive, 'format' => 'tar', 'mode' => '0600']],
                'unpack-guest-checkout' => ['node' => $node, 'action' => 'archive.unpack.new', 'migrate' => 'unpack', 'budget_ms' => 600_000,
                    'input' => ['at' => $at, 'archive' => $archive, 'destination' => $destination, 'format' => 'tar', 'replace_empty' => true,
                        'owner' => ['uid' => $uid, 'gid' => $gid, 'mode' => '2770']]],
                'read-guest-git' => ['node' => $node, 'action' => 'git.worktree.read', 'migrate' => 'guest-git', 'branch' => $branch,
                    'input' => ['worktree' => $destination, 'at' => [...$at, 'user' => 'agent'], 'budget_ms' => 3_000]],
            ],
            'retire' => [
                'read-retirement-parent' => ['node' => $node, 'action' => 'directory.read', 'migrate' => 'retention-parent',
                    'input' => ['path' => dirname($retained)]],
                'prepare-retained-checkout' => ['node' => $node, 'action' => 'directory.create.private', 'migrate' => 'retention-root',
                    'input' => ['path' => $retained]],
                'write-retention-receipt' => ['node' => $node, 'action' => 'file.create_if_absent', 'migrate' => 'retention-receipt',
                    'input' => ['path' => $retained.'/retained.json', 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']]],
                'recheck-host-checkout' => ['node' => $node, 'action' => 'archive.pack', 'migrate' => 'recheck', 'budget_ms' => 600_000,
                    'input' => ['source' => $source, 'archive' => $archive, 'format' => 'tar', 'mode' => '0600']],
                'retire-host-checkout' => ['node' => $node, 'action' => 'directory.retire', 'migrate' => 'retire',
                    'input' => ['source' => $source, 'destination' => $retained.'/'.hash('sha256', $source)]],
            ],
            'cleanup' => [
                'drop-unused-retention-root' => ['node' => $node, 'action' => 'directory.discard', 'migrate' => 'discard-retention',
                    'cleanup_after' => 'prepare-retained-checkout', 'before_cutover' => 'retire-host-checkout',
                    'input' => ['path' => $retained, 'staging' => $retained.'-discard']],
                'drop-checkout-archive' => ['node' => $node, 'action' => 'directory.discard', 'migrate' => 'discard-stage',
                    'cleanup_after' => 'stage-checkout-archive', 'input' => ['path' => $stage, 'staging' => $stage.'-discard']],
            ],
        ];
    }
}
