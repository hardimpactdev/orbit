<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;

final readonly class RustFleetCliConverge
{
    private const string Kind = 'fleet.cli_converge';

    private const string Path = '/usr/local/bin/orbit';

    private const array Actions = ['executable.inspect', 'file.read', 'file.download.ensure', 'file.ensure'];

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param list<array<string,mixed>> $nodes
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(array $nodes): ?array
    {
        $qualified = config()->array('orbit.rust_fleet_cli_nodes');
        $steps = [];
        $hasHost = false;
        foreach ($nodes as $node) {
            $id = $node['node_id'];
            if (! is_int($id)) {
                return null;
            }
            $skip = $node['skip_reason'];
            $error = $node['plan_error'];
            if (is_string($skip) || is_string($error)) {
                $steps[$id.'-inspect'] = ['node' => $id, 'action' => 'executable.inspect', 'input' => [],
                    'skip' => $skip, 'plan_error' => $error];

                continue;
            }

            $release = $node['release'];
            $user = $node['user'];
            if (! in_array((string) $id, $qualified, true) || ! is_array($release)
                || ! is_string($user) || $user === 'root' || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $user) !== 1
                || ! is_string($version = $release['version'] ?? null) || preg_match('/\A0\.[1-9][0-9]{0,9}\.0\z/D', $version) !== 1
                || ! is_string($url = $release['url'] ?? null) || preg_match('~\Ahttps://(?:[A-Za-z0-9-]+\.)+[A-Za-z]+/[^\s]+\z~D', $url) !== 1
                || ! is_string($sha = $release['sha256'] ?? null) || preg_match('/\A[0-9a-f]{64}\z/D', $sha) !== 1
                || ! is_string($profile = $node['profile']) || strlen($profile) > 1024 * 1024
                || ! $this->worker->available(self::Kind, $id, self::Actions,
                    ['file.download.ensure_expected_digest', 'file.ensure_expected_link', 'file.read_entries'])) {
                return null;
            }

            $hasHost = true;
            $inspect = ['action' => 'executable.inspect', 'input' => ['path' => self::Path, 'user' => $user, 'banner' => 'Orbit'],
                'expect' => true, 'capture' => true, 'version' => $version];
            $candidate = self::Path.'-'.$version;
            $target = basename($candidate);
            $owner = ['user' => 'root', 'group' => 'root'];
            $metadata = ['state' => 'present', 'uid' => 0, 'gid' => 0];
            $members = [
                'inspect' => $inspect,
                'link-before' => ['action' => 'file.read', 'input' => ['path' => self::Path, 'link_revision' => true], 'expect' => true, 'capture' => true],
                'disk-before' => ['action' => 'file.read', 'input' => ['path' => $candidate], 'expect' => true, 'capture' => true],
                'download' => ['action' => 'file.download.ensure', 'input' => ['path' => $candidate, 'url' => $url,
                    'redirect_hosts' => parse_url($url, PHP_URL_HOST) === 'github.com' ? ['release-assets.githubusercontent.com'] : [],
                    'sha256' => $sha, 'max_bytes' => 268_435_456, 'budget_ms' => 90_000, 'owner' => [...$owner, 'mode' => '0755']],
                    'receipt_expect' => ['sha256' => $sha, 'uid' => 0, 'gid' => 0, 'mode' => 0755], 'download_changes' => true],
                'candidate' => [...$inspect, 'input' => [...$inspect['input'], 'path' => $candidate],
                    'expect' => ['version' => $version, 'exact' => true]],
                'publish' => ['action' => 'file.ensure', 'input' => ['state' => 'link', 'path' => self::Path, 'target' => $target, ...$owner]],
                'link-after' => ['action' => 'file.read', 'input' => ['path' => self::Path, 'entries' => ['limit' => 1]],
                    'expect' => [...$metadata, 'type' => 'symlink', 'listing' => ['state' => 'target', 'target' => $target]]],
                'active' => $inspect,
                'directory' => ['action' => 'file.ensure', 'input' => ['state' => 'directory', 'path' => '/root/.orbit',
                    'owner' => [...$owner, 'mode' => '0700']]],
                'profile' => ['action' => 'file.ensure', 'input' => ['state' => 'file', 'path' => '/root/.orbit/config.json',
                    'owner' => [...$owner, 'mode' => '0600'], 'content' => ['blob' => ['base64' => base64_encode($profile)]]]],
                'directory-after' => ['action' => 'file.read', 'input' => ['path' => '/root/.orbit'],
                    'expect' => [...$metadata, 'type' => 'directory', 'mode' => '0700']],
                'profile-after' => ['action' => 'file.read', 'input' => ['path' => '/root/.orbit/config.json'],
                    'expect' => [...$metadata, 'type' => 'file', 'mode' => '0600', 'sha256' => hash('sha256', $profile)]],
            ];
            foreach ($members as $phase => $step) {
                $steps[$id.'-'.$phase] = ['node' => $id, 'version' => $version, ...$step];
            }
        }

        return $hasHost ? $steps : null;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->worker->bind($operation, $steps);
    }
}
