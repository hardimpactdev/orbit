<?php

declare(strict_types=1);

namespace App\Domain\InstanceMigration;

use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceImage;
use App\Domain\Instances\InstanceMachineName;
use App\Domain\Routes\RouteExecutionProof;
use App\Models\Operation;
use App\Support\ValidatedData;
use RuntimeException;

/** Renders the freshly launched default's boot and seed files as typed guest orders. */
final class RustInstanceMigrateRuntime
{
    /**
     * @return array{stopped:array<string,array<string,mixed>>,running:array<string,array<string,mixed>>,seed:array<string,array<string,mixed>>}
     */
    public static function steps(Operation $operation, string $rootCertificate, string $runtimeSource): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $container = ValidatedData::object($operation->input['container']);
        $at = ['instance' => ['project' => ValidatedData::string($container['project']), 'name' => ValidatedData::string($container['name'])]];
        $machine = ValidatedData::object($container['machine_name']);
        $application = ValidatedData::object($container['app_account']);
        if ($application['path'] !== InstanceImage::AppUserSwap
            || preg_match('~\A/opt/orbit-runtime/vite-plus/[a-f0-9]{12}/js_runtime\z~D', $runtimeSource) !== 1 || isset($container['inner_volume'])
            || ($container['private_names'] ?? []) !== []) {
            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
        }
        $root = ['uid' => 0, 'gid' => 0, 'mode' => '0644'];
        $agentFolder = [...$root, 'mode' => '0644'];
        $unit = 'orbit-migration-app-account.service';
        $unitPath = '/etc/systemd/system/'.$unit;
        $bootAccount = "[Unit]\nDescription=Initialize Orbit app account\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=".InstanceImage::AppUserSwap.
            "\n\n[Install]\nWantedBy=multi-user.target\n";
        $mask = InstanceImage::waitOnlineMask();
        $stopped = [
            'mask-migration-network-wait' => self::link($node, $at, $mask['path'], $mask['target']),
            'write-migration-machine-info' => self::file($node, $at, '/etc/machine-info', InstanceMachineName::machineInfo(
                ValidatedData::string($machine['pretty'])), $root),
            'write-migration-app-account' => self::file($node, $at, InstanceImage::AppUserSwap,
                ValidatedData::string($application['content']), [...$root, 'mode' => '0755']),
            'write-migration-app-account-unit' => self::file($node, $at, $unitPath, $bootAccount, $root),
        ];
        $running = [
            'await-migration-systemd' => ['node' => $node, 'action' => 'systemd.unit.read', 'migrate' => 'boot-systemd',
                'budget_ms' => 60_000, 'resend_ms' => 1_000,
                'input' => ['unit' => 'basic.target', 'budget_ms' => 5_000, 'at' => $at],
                'expect' => ['load_state' => 'loaded', 'active_state' => 'active']],
            'prepare-migration-app-account' => ['node' => $node, 'action' => 'systemd.unit.ensure',
                'input' => ['unit' => $unit, 'enabled' => false, 'state' => 'running', 'budget_ms' => 60_000, 'strict' => true, 'at' => $at]],
            'read-migration-app-account' => ['node' => $node, 'action' => 'account.read',
                'input' => ['user' => InstanceHostIntent::AppUser, 'at' => $at],
                'expect' => ['state' => 'present', 'uid' => InstanceHostIntent::AppUid, 'gid' => InstanceHostIntent::AppGid]],
            'drop-migration-app-account-unit' => ['node' => $node, 'action' => 'file.ensure',
                'input' => ['state' => 'absent', 'path' => $unitPath, 'at' => $at]],
            'name-migration-guest' => ['node' => $node, 'action' => 'hostname.ensure',
                'input' => ['hostname' => ValidatedData::string($machine['hostname']), 'at' => $at]],
        ];
        if (is_string($container['php'] ?? null)) {
            $running['link-migration-php'] = self::link($node, $at, '/usr/local/bin/php', $container['php']);
        }
        foreach (['/etc/orbit/php', '/etc/orbit/php/conf.d'] as $directory) {
            $running['create-migration-php-directory-'.count($running)] = ['node' => $node, 'action' => 'file.ensure',
                'input' => ['state' => 'directory', 'path' => $directory, 'at' => $at, 'owner' => [...$root, 'mode' => '0755']]];
        }
        $running['write-migration-php-settings'] = self::file($node, $at, '/etc/orbit/php/conf.d/99-orbit-runtime.ini',
            "memory_limit = 1G\nauto_prepend_file = /opt/orbit-runtime/current/php-data-bridge/bridge/prepend.php\nzend.exception_ignore_args = 1\nsession.upload_progress.enabled = 0\n", $root);
        if (is_string($container['php_cli_ini'] ?? null)) {
            $running['write-migration-cli-php-settings'] = self::file($node, $at, '/etc/orbit/php/php-cli.ini', $container['php_cli_ini'], $root);
        }
        $running += self::nodeStore($operation, $node, $at, $runtimeSource);

        $parents = [];
        $seedFiles = [];
        $observeSeed = [];
        $manifest = ['files' => [], 'links' => [], 'folders' => [], 'bundles' => [], 'nss' => [], 'inventories' => []];
        $addParents = static function (string $path, array $owner) use (&$seedFiles, &$parents, $at, $node): void {
            $directory = '';
            foreach (explode('/', trim(dirname($path), '/')) as $part) {
                if ($part === '' || in_array($part, ['.', '..'], true)) {
                    throw new RuntimeException('instance.migrate_checkout_binding_invalid');
                }
                $directory .= '/'.$part;
                if (isset($parents[$directory])) {
                    continue;
                }
                $parents[$directory] = true;
                $seedFiles['seed-folder-'.count($seedFiles)] = ['node' => $node, 'action' => 'file.ensure',
                    'input' => ['state' => 'directory', 'path' => $directory, 'at' => $at,
                        'owner' => [...$owner, 'mode' => $owner['uid'] === 0 ? '0755' : '0700']]];
            }
        };
        foreach (RouteExecutionProof::objects($container['seed_files']) as $row) {
            $kind = array_key_first($row);
            if ($kind === null || count($row) !== 1) {
                throw new RuntimeException('instance.migrate_checkout_binding_invalid');
            }
            $file = ValidatedData::object($row[$kind]);
            $path = ValidatedData::string($file['path']);
            $owner = ['uid' => $file['uid'] ?? 0, 'gid' => $file['gid'] ?? 0, 'mode' => $file['mode'] ?? '0644'];
            switch ($kind) {
                case 'file':
                    if (($file['parents'] ?? false) === true) {
                        $addParents($path, $owner);
                    }
                    $bytes = ValidatedData::string($file['content']);
                    $seedFiles['seed-file-'.count($seedFiles)] = self::file($node, $at, $path, $bytes, $owner);
                    $manifest['files'][$path] = [...$owner, 'sha256' => hash('sha256', $bytes)];
                    break;
                case 'link':
                    if (isset($file['owner'])) {
                        $addParents($path, [...$root, ...ValidatedData::object($file['owner'])]);
                    }
                    $target = ValidatedData::string($file['target']);
                    $seedFiles['seed-link-'.count($seedFiles)] = self::link($node, $at, $path, $target);
                    $manifest['links'][$path] = $target;
                    break;
                case 'folder':
                    $addParents($path.'/placeholder', $agentFolder);
                    $children = [];
                    foreach (RouteExecutionProof::objects($file['files']) as $child) {
                        $name = ValidatedData::string($child['path']);
                        if ($name === '' || str_starts_with($name, '/') || in_array('..', explode('/', $name), true)) {
                            throw new RuntimeException('instance.migrate_checkout_binding_invalid');
                        }
                        $target = $path.'/'.$name;
                        $addParents($target, $agentFolder);
                        $bytes = ValidatedData::string($child['content']);
                        $seedFiles['seed-agent-file-'.count($seedFiles)] = self::file($node, $at, $target, $bytes, $agentFolder);
                        $children[$name] = hash('sha256', $bytes);
                    }
                    $manifest['folders'][$path] = ['files' => (object) $children,
                        'skills' => array_any(array_keys($children), static fn (string $name): bool => str_starts_with($name, '.skills/'))];
                    break;
                case 'trust':
                    $hash = openssl_x509_parse($rootCertificate)['hash'] ?? null;
                    if (! is_string($hash) || preg_match('/\A[a-f0-9]{8}\z/D', $hash) !== 1) {
                        throw new RuntimeException('instance.migrate_checkout_binding_invalid');
                    }
                    $folder = ValidatedData::string($file['hash_directory']);
                    $named = $folder.'/'.basename($path, '.crt').'.pem';
                    $bundle = $folder.'/ca-certificates.crt';
                    $hashLink = $folder.'/'.$hash.'.0';
                    $seedFiles['seed-trust-certificate-'.count($seedFiles)] = self::file($node, $at, $path, $rootCertificate, $owner);
                    $seedFiles['seed-trust-name-'.count($seedFiles)] = self::link($node, $at, $named, $path);
                    $seedFiles['seed-trust-hash-'.count($seedFiles)] = self::link($node, $at, $hashLink, $named);
                    $manifest['files'][$path] = [...$owner, 'sha256' => hash('sha256', $rootCertificate)];
                    $manifest['links'][$named] = $path;
                    $manifest['links'][$hashLink] = $named;
                    $read = 'seed-trust-read-'.count($seedFiles);
                    $seedFiles[$read] = ['node' => $node, 'action' => 'file.read', 'migrate' => 'seed-material',
                        'input' => ['path' => $bundle, 'at' => $at], 'expect' => ['state' => 'present', 'type' => 'file']];
                    $seedFiles['seed-trust-bundle-'.count($seedFiles)] = ['node' => $node, 'action' => 'ca.trust.ensure', 'migrate' => 'trust-bundle',
                        'binding' => $read, 'input' => ['state' => 'guest_bundle', 'path' => $bundle, 'at' => $at,
                            'certificate' => ['blob' => ['base64' => base64_encode($rootCertificate)]]]];
                    $manifest['bundles'][$bundle] = self::observeContents($observeSeed, $node, $at, $bundle, 16);
                    break;
                case 'nss':
                    foreach (ValidatedData::stringList($file['directories']) as $directory) {
                        $addParents($directory.'/placeholder', [...$owner, 'mode' => ValidatedData::string($file['directory_mode'])]);
                    }
                    $seedFiles['seed-trust-nss-'.count($seedFiles)] = ['node' => $node, 'action' => 'ca.trust.ensure',
                        'input' => ['state' => 'guest_nss', 'path' => $path, 'at' => $at, 'owner' => $owner,
                            'home' => ValidatedData::string($file['home']), 'package' => ValidatedData::string($file['library']),
                            'version' => ValidatedData::string($file['version']), 'entry' => ValidatedData::string($file['entry'])]];
                    $manifest['nss'][$path] = ['version' => $file['version'],
                        'reads' => self::observeContents($observeSeed, $node, $at, $path, 1)];
                    break;
                default:
                    throw new RuntimeException('instance.migrate_checkout_binding_invalid');
            }
        }

        foreach (['/etc/systemd/system/multi-user.target.wants', '/etc/systemd/system', '/etc/orbit/processes',
            '/etc/systemd/system/sockets.target.wants', '/etc/systemd/system/timers.target.wants', '/etc/orbit/schedules'] as $directory) {
            $step = 'read-seed-inventory-'.count($observeSeed);
            $observeSeed[$step] = ['node' => $node, 'action' => 'file.read', 'migrate' => 'seed-inventory',
                'input' => ['path' => $directory, 'at' => $at, 'entries' => ['limit' => 64, 'allow_stopped' => true]]];
            $manifest['inventories'][$directory] = $step;
        }
        $observeSeed['write-first-seed-manifest'] = ['node' => $node, 'action' => 'file.ensure', 'migrate' => 'seed-manifest',
            'manifest' => $manifest, 'input' => ['state' => 'file', 'path' => '/etc/orbit/seed-manifest.json', 'at' => $at, 'owner' => $root]];

        return ['stopped' => [...$stopped, ...$seedFiles], 'running' => $running, 'seed' => $observeSeed];
    }

    /** @param array<string,mixed> $at
     * @param  array<string,mixed>  $owner
     * @return array<string,mixed>
     */
    private static function file(int $node, array $at, string $path, string $bytes, array $owner): array
    {
        return ['node' => $node, 'action' => 'file.ensure',
            'input' => ['state' => 'file', 'path' => $path, 'at' => $at, 'owner' => $owner,
                'content' => ['blob' => ['base64' => base64_encode($bytes)]], ...($owner['mode'] === '0600' ? ['private' => true] : [])]];
    }

    /** @param array<string,mixed> $at
     * @return array<string,mixed>
     */
    private static function link(int $node, array $at, string $path, string $target): array
    {
        return ['node' => $node, 'action' => 'file.ensure',
            'input' => ['state' => 'link', 'path' => $path, 'target' => $target, 'at' => $at]];
    }

    /**
     * @param  array<string,array<string,mixed>>  $steps
     * @param  array<string,mixed>  $at
     * @return list<string>
     */
    private static function observeContents(array &$steps, int $node, array $at, string $path, int $parts): array
    {
        $reads = [];
        for ($index = 0; $index < $parts; $index++) {
            $name = 'read-seed-material-'.count($steps);
            $reads[] = $name;
            $steps[$name] = ['node' => $node, 'action' => 'file.read', 'migrate' => 'seed-material', 'input' => ['path' => $path, 'at' => $at,
                'content' => ['offset' => $index * 32768, 'length' => 32768]],
                'expect' => ['state' => 'present', 'type' => 'file']];
        }

        return $reads;
    }

    /** @param array<string,mixed> $at
     * @return array<string,array<string,mixed>>
     */
    private static function nodeStore(Operation $operation, int $node, array $at, string $runtimeSource): array
    {
        $stage = "/var/tmp/instance-migrate-runtime-{$operation->id}";
        $archive = $stage.'/node.tar';
        $destination = '/var/lib/orbit/vite-plus-home/js_runtime';

        return [
            'read-migration-runtime-source' => ['node' => $node, 'action' => 'directory.read', 'migrate' => 'runtime-source',
                'input' => ['path' => $runtimeSource]],
            'create-migration-runtime-stage' => ['node' => $node, 'action' => 'directory.create.private', 'migrate' => 'stage',
                'input' => ['path' => $stage]],
            'pack-migration-runtime' => ['node' => $node, 'action' => 'archive.pack', 'migrate' => 'runtime-pack',
                'input' => ['source' => $runtimeSource, 'archive' => $archive, 'format' => 'tar', 'mode' => '0600']],
            'read-migration-runtime-link' => ['node' => $node, 'action' => 'file.read',
                'input' => ['path' => $destination, 'at' => $at, 'entries' => ['limit' => 1, 'allow_stopped' => true]],
                'expect' => ['state' => 'present', 'type' => 'symlink',
                    'listing' => ['state' => 'target', 'target' => InstanceHostIntent::RuntimeFolder.'/current/vite-plus-home/js_runtime']]],
            'unlink-migration-runtime' => ['node' => $node, 'action' => 'file.ensure',
                'input' => ['state' => 'absent', 'path' => $destination, 'at' => $at]],
            'unpack-migration-runtime' => ['node' => $node, 'action' => 'archive.unpack.new', 'migrate' => 'runtime-unpack',
                'input' => ['at' => $at, 'archive' => $archive, 'destination' => $destination, 'format' => 'tar',
                    'owner' => ['uid' => InstanceHostIntent::AppUid, 'gid' => InstanceHostIntent::AppGid, 'mode' => '2770']]],
            'discard-migration-runtime-stage' => ['node' => $node, 'action' => 'directory.discard', 'migrate' => 'runtime-discard',
                'cleanup_after' => 'create-migration-runtime-stage', 'input' => ['path' => $stage, 'staging' => $stage.'-discard']],
        ];
    }
}
