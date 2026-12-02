<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Actions\Processes\UpgradeProcessAction;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Process;
use App\Support\ValidatedData;

/** Qualifies and freezes the Node-local release graph for the receipt worker. */
final readonly class RustProcessUpgrade
{
    private const array Actions = ['account.read', 'file.read', 'file.ensure', 'file.download.ensure', 'archive.unpack',
        'file.executable.version', 'directory.publish_if_absent', 'systemd.unit.restart', 'systemd.unit.read'];

    private const array Features = ['file.read_entries', 'file.read_resolve', 'archive.unpack_owner', 'systemd.unit.read_stability'];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array<string,mixed> $input
     * @return array{before:string,prune:list<string>,steps:array<string,array<string,mixed>>}|null
     */
    public function select(Process $process, array $input): ?array
    {
        $kind = UpgradeProcessAction::Kind;
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        $asset = ValidatedData::string($input['asset']);
        $format = str_ends_with($asset, '.tar.gz') ? 'tar.gz' : (str_ends_with($asset, '.tar') ? 'tar' : null);
        $args = ValidatedData::stringList($input['version_args']);
        $probe = match ($args) {
            ['--version'] => 'long_version',
            ['-V'] => 'short_version',
            ['version'] => 'version_subcommand',
            ['--help'] => 'help',
            default => null,
        };
        $features = $probe === null ? self::Features : [...self::Features, 'file.executable.version_typed_probe'];
        if (($args !== [] && $probe === null) || ! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)
            || $node->platform !== 'linux' || $node->placementEnvironment() !== 'development'
            || $node->user === 'root' || $process->owner_type !== Node::class || $process->owner_id !== $node->id
            || $format === null || ! $this->plans->available($kind, $node->id, self::Actions, $features)) {
            return null;
        }
        $folder = ValidatedData::string($input['folder']);
        $releases = $folder.'/releases';
        $current = $folder.'/current';
        $version = ValidatedData::string($input['version']);
        $target = $releases.'/'.$version;
        $initial = $this->plans->read($node->id, [
            'folder' => ['file.read', ['path' => $folder]],
            'canonical-folder' => ['file.read', ['path' => $folder, 'resolve' => true]],
            'canonical-store' => ['file.read', ['path' => $releases, 'resolve' => true]],
            'current' => ['file.read', ['path' => $current, 'entries' => ['limit' => 1]]],
            'account' => ['account.read', ['user' => $node->user]],
        ]);
        if ($initial === null || ($initial['folder']['type'] ?? null) !== 'directory'
            || ($initial['canonical-folder']['resolved_path'] ?? null) !== $folder
            || ($initial['canonical-store']['resolved_path'] ?? null) !== $releases
            || ($initial['account']['state'] ?? null) !== 'present'
            || ($initial['account']['user'] ?? null) !== $node->user) {
            return null;
        }
        $owner = $initial['account'];
        $uid = $owner['uid'] ?? null;
        $gid = $owner['gid'] ?? null;
        $group = $owner['group'] ?? null;
        $link = data_get($initial, 'current.listing.target');
        if (! is_int($uid) || $uid <= 0 || ! is_int($gid) || $gid <= 0 || ! is_string($group)
            || ($initial['folder']['uid'] ?? null) !== $uid || ($initial['folder']['gid'] ?? null) !== $gid
            || ! is_string($link) || preg_match('#\Areleases/([A-Za-z0-9][A-Za-z0-9._+-]{0,63})\z#D', $link, $name) !== 1) {
            return null;
        }
        $before = $name[1];
        $inventory = $this->inventory($node->id, $releases);
        if ($inventory === null || ($inventory[$before] ?? null) !== 'directory'
            || (isset($inventory[$version]) && $inventory[$version] !== 'directory')) {
            return null;
        }
        $reuse = isset($inventory[$version]);
        $digest = ValidatedData::string($input['sha256']);
        $marker = $target.'/.orbit-sha256';
        $markerSha = null;
        if ($reuse) {
            $answer = $this->plans->read($node->id, ['marker' => ['file.read', ['path' => $marker, 'content' => ['offset' => 0, 'length' => 128]]]]);
            $text = data_get($answer, 'marker.content.base64');
            $bytes = is_string($text) ? base64_decode($text, true) : false;
            if ($bytes === false || trim($bytes) !== $digest || ($answer['marker']['size'] ?? null) !== strlen($bytes)) {
                return null;
            }
            $markerSha = hash('sha256', $bytes);
        }
        $phase = [
            'canonical-folder' => self::read($folder, ['resolved_path' => $folder], resolve: true),
            'canonical-store' => self::read($releases, ['resolved_path' => $releases], resolve: true),
            'pin-current' => self::read($current, ['listing' => ['state' => 'target', 'target' => $link]], entries: ['limit' => 1]),
        ];
        $phase += self::scanSteps('initial', $releases, $inventory);
        $guard = ['uid' => $uid, 'gid' => $gid];
        $fileOwner = ['user' => $node->user, 'group' => $group, 'mode' => '0644'];
        $staging = $releases.'/.staging-'.$version.'-'.bin2hex(random_bytes(8));
        $checked = $reuse ? $target : $staging.'/unpacked';
        $binary = ValidatedData::string($input['binary']);
        $path = $checked.'/'.$binary;
        if ($reuse) {
            $phase['check-existing-marker'] = self::read($marker, ['type' => 'file', 'sha256' => $markerSha]);
        } else {
            $phase['create-stage'] = ['action' => 'file.ensure', 'input' => ['path' => $staging, 'state' => 'directory',
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0755']]];
            $phase['download-archive'] = ['action' => 'file.download.ensure', 'input' => [
                'path' => $staging.'/archive', 'url' => $input['url'], 'sha256' => $digest, 'max_bytes' => 256 * 1024 * 1024,
                'redirect_hosts' => ['release-assets.githubusercontent.com', 'objects.githubusercontent.com', 'github-releases.githubusercontent.com'],
                'budget_ms' => 90_000, 'expected' => 'absent', 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'],
            ], 'receipt_expect' => ['sha256' => $digest, 'uid' => 0, 'gid' => 0, 'mode' => 0600]];
            $phase['unpack-archive'] = ['action' => 'archive.unpack', 'input' => [
                'archive' => $staging.'/archive', 'sha256' => $digest, 'destination' => $checked, 'format' => $format, 'owner' => $guard,
            ]];
            $phase['mark-release'] = ['action' => 'file.ensure', 'input' => [
                'path' => $checked.'/.orbit-sha256', 'state' => 'file', 'owner' => $fileOwner,
                'content' => ['blob' => ['base64' => base64_encode($digest)]],
            ]];
        }
        $binaryExpect = ['type' => 'file', 'execute_owner' => true, ...$guard];
        $phase['read-binary'] = [...self::read($path, $binaryExpect), 'capture' => true];
        if ($probe !== null) {
            $phase['check-version'] = ['action' => 'file.executable.version', 'input' => [
                'path' => $path, 'working_directory' => $checked, ...$guard, 'probe' => $probe, 'version' => $version, 'seconds' => 10,
            ], 'input_from' => ['step' => 'read-binary', 'field' => 'sha256', 'target' => 'sha256']];
        }
        if (! $reuse) {
            $phase['publish-release'] = ['action' => 'directory.publish_if_absent', 'input' => ['source' => $checked, 'path' => $target, ...$guard]];
        }
        $phase['verify-published'] = [...self::read($target.'/'.$binary, $binaryExpect),
            'expect_from' => ['step' => 'read-binary', 'field' => 'sha256']];
        if (! $reuse) {
            $phase['clean-stage'] = self::remove($staging);
        }
        $phase += self::activation('', $current, $version, ValidatedData::string($input['name']), $fileOwner);
        $inventory[$version] = 'directory';
        $previous = $input['previous_version'] ?? null;
        $prune = $before === $version ? [] : array_values(array_filter(array_keys($inventory), static fn (string|int $release): bool => preg_match('/\Av?[0-9][0-9A-Za-z._+-]*\z/D', (string) $release) === 1 && $inventory[$release] === 'directory'
                && ! in_array((string) $release, [$before, $version, $previous], true)));
        $prune = array_map(strval(...), $prune);
        sort($prune, SORT_STRING);
        if ($prune !== []) {
            $guardReads = self::scanSteps('prune', $releases, $inventory);
            $guardReads['prune-current'] = self::read($current, ['resolved_path' => $target], resolve: true);
            foreach ($guardReads as $name => $spec) {
                $phase[$name] = [...$spec, 'optional' => true, 'ignore_failure' => true];
            }
            $observations = array_keys($guardReads);
            foreach ($prune as $index => $release) {
                $bestEffort = ['optional' => true, 'ignore_failure' => true, 'require_done' => $observations];
                $phase['prune-'.$index] = [...self::remove($releases.'/'.$release), ...$bestEffort];
                $phase['verify-pruned-'.$index] = [...self::read($releases.'/'.$release, ['state' => 'absent']), ...$bestEffort];
            }
        }
        if (! $reuse) {
            $phase['recover-stage-cleanup'] = [...self::remove($staging), 'cleanup_after' => 'create-stage', 'cleanup_published' => true, 'only_before' => 'switch-current'];
        }
        $rollback = null;
        foreach (self::activation('restore-', $current, $before, ValidatedData::string($input['name']), $fileOwner) as $name => $spec) {
            $phase[$name] = [...$spec, 'rollback_from' => 'switch-current', 'rollback_until' => 'verify-stability',
                ...($rollback === null ? [] : ['require_done' => [$rollback]])];
            $rollback = $name;
        }

        return ['before' => $before, 'prune' => $prune, 'steps' => $phase];
    }

    /** @return array<array-key,string>|null */
    private function inventory(int $node, string $releases): ?array
    {
        $names = [];
        $after = null;
        for ($page = 0; $page < 64; $page++) {
            $input = ['path' => $releases, 'entries' => ['limit' => 64, ...($after === null ? [] : ['after' => $after])]];
            $listing = data_get($this->plans->read($node, ['store' => ['file.read', $input]]), 'store.listing');
            if (! is_array($listing) || ($listing['state'] ?? null) !== 'names' || ! is_array($listing['names'] ?? null)) {
                return null;
            }
            $entries = ValidatedData::stringList($listing['names']);
            foreach ($entries as $entry) {
                if (preg_match('/\A[0-9A-Za-z._+-]{1,255}\z/D', $entry) !== 1 || in_array($entry, ['.', '..'], true) || isset($names[$entry])) {
                    return null;
                }
                $names[$entry] = $releases.'/'.$entry;
            }
            if (($listing['truncated'] ?? null) === false) {
                $result = [];
                foreach (array_chunk($names, 64, preserve_keys: true) as $batch) {
                    $reads = [];
                    foreach ($batch as $name => $path) {
                        $reads[(string) $name] = ['file.read', ['path' => $path]];
                    }
                    $states = $this->plans->read($node, $reads);
                    if ($states === null) {
                        return null;
                    }
                    foreach ($states as $name => $state) {
                        if (! in_array($state['type'] ?? null, ['directory', 'file'], true)) {
                            return null;
                        }
                        $result[$name] = ValidatedData::string($state['type']);
                    }
                }

                return $result;
            }
            if ($entries === [] || ($after !== null && strcmp($entries[array_key_last($entries)], $after) <= 0)) {
                return null;
            }
            $after = $entries[array_key_last($entries)];
        }

        return null;
    }

    /** @param array<array-key,string> $inventory
     * @return array<string,array<string,mixed>>
     */
    private static function scanSteps(string $prefix, string $root, array $inventory): array
    {
        $steps = [];
        $names = array_map(strval(...), array_keys($inventory));
        sort($names, SORT_STRING);
        $pages = array_chunk($names, 64) ?: [[]];
        $after = null;
        foreach ($pages as $index => $names) {
            $steps[$prefix.'-page-'.$index] = self::read($root, ['type' => 'directory', 'listing' => [
                'state' => 'names', 'names' => $names, 'truncated' => isset($pages[$index + 1]),
            ]], entries: ['limit' => 64, ...($after === null ? [] : ['after' => $after])]);
            $last = array_key_last($names);
            $after = $last === null ? null : $names[$last];
        }
        foreach (array_keys($inventory) as $index => $name) {
            $steps[$prefix.'-entry-'.$index] = self::read($root.'/'.$name, ['type' => $inventory[$name]]);
        }

        return $steps;
    }

    /** @param array<string,mixed> $owner
     * @return array<string,array<string,mixed>>
     */
    private static function activation(string $prefix, string $current, string $version, string $unit, array $owner): array
    {
        $target = 'releases/'.$version;
        $stability = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => 20_000, 'stability' => true], 'expect' => ['active_state' => 'active']];

        return [
            $prefix.'switch-current' => ['action' => 'file.ensure', 'input' => ['path' => $current, 'state' => 'link', 'target' => $target,
                ...array_diff_key($owner, ['mode' => true])]],
            $prefix.'read-current' => self::read($current, ['listing' => ['state' => 'target', 'target' => $target]], entries: ['limit' => 1]),
            $prefix.'restart-unit' => ['action' => 'systemd.unit.restart', 'input' => ['unit' => $unit, 'budget_ms' => 60_000],
                'receipt_expect' => ['state' => 'restarted']],
            $prefix.'read-stability' => [...$stability, 'capture' => true],
            $prefix.'verify-stability' => [...$stability, 'delay_after' => $prefix.'read-stability', 'delay_ms' => 10_000,
                'expect_from' => ['step' => $prefix.'read-stability', 'field' => 'n_restarts']],
        ];
    }

    /** @param array<string,mixed> $expect
     * @param  array<string,mixed>|null  $entries
     * @return array<string,mixed>
     */
    private static function read(string $path, array $expect, bool $resolve = false, ?array $entries = null): array
    {
        return ['action' => 'file.read', 'input' => ['path' => $path, ...($resolve ? ['resolve' => true] : []),
            ...($entries === null ? [] : ['entries' => $entries])], 'expect' => ['state' => 'present', ...$expect]];
    }

    /** @return array<string,mixed> */
    private static function remove(string $path): array
    {
        return ['action' => 'file.ensure', 'input' => ['path' => $path, 'state' => 'absent', 'recursive' => true]];
    }
}
