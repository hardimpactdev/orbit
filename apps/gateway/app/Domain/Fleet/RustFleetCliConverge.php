<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use LogicException;

final readonly class RustFleetCliConverge
{
    private const string Kind = 'fleet.cli_converge';

    private const string Path = '/usr/local/bin/orbit';

    private const array Actions = ['executable.inspect', 'file.read', 'file.download.ensure', 'file.ensure'];

    public function __construct(private RustReceiptPlan $worker) {}

    /**
     * The admitted rows, with `plan_error` set on a row that would install but whose release, account or profile the plan
     * cannot use, so the Node fails at admission with that code instead of sending an order.
     *
     * @param  list<array<string,mixed>>  $nodes
     * @return list<array<string,mixed>>
     */
    public function admitted(array $nodes): array
    {
        return array_map(static function (array $node): array {
            $release = $node['release'];
            $user = $node['user'];
            if (! is_string($node['skip_reason']) && ! is_string($node['plan_error']) && (! is_array($release)
                || ! is_string($user) || $user === 'root' || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $user) !== 1
                || ! is_string($release['version'] ?? null) || preg_match('/\A0\.[1-9][0-9]{0,9}\.0\z/D', $release['version']) !== 1
                || ! is_string($release['url'] ?? null) || preg_match('~\Ahttps://(?:[A-Za-z0-9-]+\.)+[A-Za-z]+/[^\s]+\z~D', $release['url']) !== 1
                || ! is_string($release['sha256'] ?? null) || preg_match('/\A[0-9a-f]{64}\z/D', $release['sha256']) !== 1
                || ! is_string($node['profile']) || strlen($node['profile']) > 1024 * 1024)) {
                $node['plan_error'] = 'fleet.cli_plan_failed';
            }

            return $node;
        }, $nodes);
    }

    /**
     * The receipt plan of every admitted Node ({@see self::admitted()}). A Node that is skipped, or whose release could not
     * be planned, gets one `inspect` step that ends at admission without an order. A Node that would install must have an
     * executor that reports every action and feature the plan sends, or the whole admission is refused and nothing is
     * recorded.
     *
     * @param  list<array<string,mixed>>  $nodes
     * @return array<string,array<string,mixed>>
     */
    public function plan(array $nodes): array
    {
        $steps = [];
        foreach ($nodes as $node) {
            $id = $node['node_id'];
            if (! is_int($id)) {
                throw new LogicException('A fleet CLI member needs its Node ID.');
            }
            $skip = $node['skip_reason'];
            $error = $node['plan_error'];
            if (is_string($skip) || is_string($error)) {
                $steps[$id.'-inspect'] = ['node' => $id, 'action' => 'executable.inspect', 'input' => [],
                    'skip' => $skip, 'plan_error' => $error];

                continue;
            }
            if (! $this->worker->available(self::Kind, $id, self::Actions,
                ['file.download.ensure_expected_digest', 'file.ensure_expected_link', 'file.read_entries'], owned: true)) {
                throw new ResourceOperationException('fleet.executor_unavailable',
                    'A Node to converge has no executor that can install the CLI.', 409, details: ['node_id' => $id]);
            }
            // admitted() checked each of these before the row reached the plan.
            $release = ValidatedData::object($node['release']);
            $version = ValidatedData::string($release['version'] ?? null);
            $url = ValidatedData::string($release['url'] ?? null);
            $sha = ValidatedData::string($release['sha256'] ?? null);
            $user = ValidatedData::string($node['user']);
            $profile = ValidatedData::string($node['profile']);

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

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->worker->bind($operation, $steps);
    }
}
