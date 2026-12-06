<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Operation;

final readonly class RustFleetRollout
{
    private const string Path = '/usr/local/bin/orbit-agent';

    private const string Unit = 'orbit-agent.service';

    private const int MaxBytes = 268_435_456;

    private const array Actions = ['file.read', 'file.download.ensure', 'systemd.unit.read', 'systemd.unit.executable.read', 'systemd.unit.restart'];

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param list<array<string,mixed>> $nodes
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(array $nodes): ?array
    {
        if (count($nodes) !== 2) {
            return null;
        }
        // Only enroll Nodes whose executor is independently installed and survives an observer restart.
        $qualified = config()->array('orbit.rust_observer_rollout_nodes');
        $steps = [];
        foreach ($nodes as $node) {
            $id = $node['node_id'] ?? null;
            $asset = $node['agent'] ?? null;
            $url = is_array($asset) ? ($asset['url'] ?? null) : null;
            $sha = is_array($asset) ? ($asset['sha256'] ?? null) : null;
            if (! is_int($id) || ! is_string($url) || ! in_array((string) $id, $qualified, true) || ($node['skip_reason'] ?? null) !== 'cli_not_required'
                || ! is_string($sha) || preg_match('/\A[0-9a-f]{64}\z/D', $sha) !== 1
                || preg_match('~\Ahttps://(?:[A-Za-z0-9-]+\.)+[A-Za-z]+/[^\s]+\z~D', $url) !== 1
                || ! $this->worker->available('fleet.rollout', $id, self::Actions, ['file.download.ensure_expected_digest', UnitStability::Feature], revision: 2)) {
                return null;
            }
            $file = ['path' => self::Path];
            $unit = ['unit' => self::Unit, 'budget_ms' => 3_000];
            $live = [...$unit, 'max_bytes' => self::MaxBytes];
            $metadata = ['type' => 'file', 'sha256' => $sha, 'uid' => 0, 'gid' => 0, 'mode' => '0755'];
            $member = [
                'disk-before' => ['action' => 'file.read', 'input' => $file, 'expect' => ['state' => 'present', 'type' => 'file'], 'capture' => true],
                'download' => ['action' => 'file.download.ensure', 'input' => [...$file, 'url' => $url,
                    'redirect_hosts' => parse_url($url, PHP_URL_HOST) === 'github.com' ? ['release-assets.githubusercontent.com'] : [],
                    'sha256' => $sha, 'max_bytes' => self::MaxBytes, 'budget_ms' => 90_000,
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0755']],
                    'fleet_rollout' => true, 'receipt_expect' => ['sha256' => $sha, 'uid' => 0, 'gid' => 0, 'mode' => 0755]],
                'policy' => ['action' => 'systemd.unit.read', 'input' => $unit,
                    'expect' => ['load_state' => 'loaded'],
                    'expect_one_of' => ['unit_file_state' => ['enabled', 'disabled']], 'capture' => true],
                'live-before' => ['action' => 'systemd.unit.executable.read', 'input' => $live,
                    'expect' => ['active_state' => 'active'], 'capture' => true, 'optional' => true],
                'restart' => ['action' => 'systemd.unit.restart', 'input' => [...$unit, 'parity' => true,
                    'call_ms' => 90_000, 'polls' => 6, 'poll_ms' => 500], 'fleet_rollout' => true, 'receipt_expect' => ['verified_restart' => true]],
                'disk-after' => ['action' => 'file.read', 'input' => $file, 'expect' => $metadata],
                'live-after' => ['action' => 'systemd.unit.executable.read', 'input' => $live,
                    'expect' => ['active_state' => 'active', 'sha256' => $sha], 'capture' => true],
                // An agent that crash-loops reads `active` right after its restart: it must keep its restart count for
                // UnitStability::DelayMs. The Node converges only when `live-stable` is done.
                'live-restarts' => UnitStability::first($unit),
                'live-stable' => UnitStability::second($id.'-live-restarts', $unit),
            ];
            foreach ($member as $phase => $step) {
                $steps[$id.'-'.$phase] = [...$step, 'node' => $id];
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
