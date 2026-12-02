<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstancePlacement;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\InstanceRuntime;
use App\Models\Node;

/** Binds the selected seed, cohort and resource names before handing execution to Rust. */
final readonly class RustSeedCopy
{
    public function __construct(private RustReceiptPlan $receipts) {}

    /**
     * @param  list<Node>  $targets
     * @param  array<string, mixed>  $admitted
     * @return array<string, array<string, mixed>>|null
     */
    public function plan(InstanceRuntime $source, array $targets, array $admitted): ?array
    {
        $inner = $source->inner_volume;
        $release = $admitted['release_base'];
        $sourceActions = ['incus.instance.read', 'incus.instance.push', 'incus.remote.read'];
        if ($inner !== null) {
            $sourceActions[] = 'incus.volume.push';
        }
        if ($release) {
            $sourceActions[] = 'incus.snapshot.ensure';
            if ($inner !== null) {
                array_push($sourceActions, 'incus.volume.read', 'incus.volume.snapshot.ensure');
            }
        }
        if (! $this->receipts->available(ProofSeeds::Kind, $source->node_id, $sourceActions, [])) {
            return null;
        }
        $targetActions = ['incus.listener.read', 'incus.instance.read', 'incus.snapshot.rename'];
        if ($inner !== null) {
            array_push($targetActions, 'incus.volume.read', 'incus.volume.snapshot.rename');
        }
        foreach ($targets as $target) {
            if (! $this->receipts->available(ProofSeeds::Kind, $target->id, $targetActions, [])) {
                return null;
            }
        }

        $project = InstancePlacement::NestedProject;
        $pool = InstanceHostIntent::Pool;
        $common = ['project' => $project, 'timeout_ms' => 3_000];
        $instance = static fn (string $name): array => ['project' => $project, 'name' => $name, 'timeout_seconds' => 3];
        $volume = static fn (string $name): array => [...$common, 'pool' => $pool, 'type' => 'custom', 'name' => $name];
        $step = static fn (int $node, string $action, array $input, string $phase, array $data = [], bool $optional = false): array => [
            'node' => $node, 'action' => $action, 'input' => $input, 'optional' => $optional,
            'seed' => ['phase' => $phase, ...$data],
            ...(str_ends_with($action, '.read') ? ['expect' => []] : []),
            ...(str_ends_with($action, '.push') ? ['budget_ms' => 1_260_000] : []),
        ];
        $from = $source->node_id;
        $steps = ['source' => $step($from, 'incus.instance.read', $instance($source->container_name), 'source')];
        foreach ($targets as $target) {
            $ip = (string) $target->wireguard_ip;
            $listen = (str_contains($ip, ':') ? '['.$ip.']' : $ip).':'.ProofSeeds::ListenerPort;
            $steps['listener-'.$target->id] = $step($target->id, 'incus.listener.read',
                ['address' => $listen, 'timeout_ms' => 3_000], 'listener', optional: true);
        }
        foreach ($targets as $target) {
            $node = $target->id;
            $targetData = ['target' => $node];
            $holder = ProofSeeds::Holder;
            $holderVolume = ProofSeeds::HolderVolume;
            $destination = ['remote' => ProofSeeds::RemotePrefix.$node, 'client_config' => '/root/.config/incus', 'project' => $project];
            $push = ['destination' => $destination, 'source_project' => $project];
            $steps['pin-'.$node] = $step($from, 'incus.remote.read', $destination, 'pin', $targetData, true);
            $steps['inspect-instance-'.$node] = $step($node, 'incus.instance.read', $instance($holder), 'inspect', $targetData, true);
            if ($inner !== null) {
                $steps['inspect-volume-'.$node] = $step($node, 'incus.volume.read', $volume($holderVolume), 'inspect', $targetData, true);
            }
            $steps['rename-instance-'.$node] = $step($node, 'incus.snapshot.rename',
                ['project' => $project, 'instance' => $holder, 'timeout_ms' => 90_000], 'rename', [...$targetData, 'half' => 'instance'], true);
            if ($inner !== null) {
                $steps['rename-volume-'.$node] = $step($node, 'incus.volume.snapshot.rename',
                    ['project' => $project, 'pool' => $pool, 'volume' => $holderVolume, 'timeout_ms' => 90_000],
                    'rename', [...$targetData, 'half' => 'volume'], true);
                $steps['push-volume-'.$node] = $step($from, 'incus.volume.push',
                    [...$push, 'source_pool' => $pool, 'source_name' => $inner, 'target_pool' => $pool, 'target_name' => $holderVolume],
                    'push', $targetData, true);
            }
            $steps['push-instance-'.$node] = $step($from, 'incus.instance.push',
                [...$push, 'source_name' => $source->container_name, 'target_name' => $holder, 'nic' => 'eth0',
                    'nic_acl' => InstanceHostIntent::NicAcl, 'disk' => $inner === null ? null : ['name' => 'inner-pool', 'source' => $holderVolume]],
                'push', $targetData, true);
            $steps['verify-instance-'.$node] = $step($node, 'incus.instance.read', $instance($holder), 'verify', $targetData, true);
            if ($inner !== null) {
                $steps['verify-volume-'.$node] = $step($node, 'incus.volume.read', $volume($holderVolume), 'verify', $targetData, true);
            }
        }
        if ($release) {
            $steps['release-read-instance'] = $step($from, 'incus.instance.read', $instance($source->container_name), 'release-read');
            if ($inner !== null) {
                $steps['release-read-volume'] = $step($from, 'incus.volume.read', $volume($inner), 'release-read');
            }
            $steps['release-instance'] = $step($from, 'incus.snapshot.ensure',
                ['project' => $project, 'instance' => $source->container_name, 'state' => 'absent', 'timeout_ms' => 90_000],
                'release');
            if ($inner !== null) {
                $steps['release-volume'] = $step($from, 'incus.volume.snapshot.ensure',
                    [...$volume($inner), 'volume' => $inner, 'timeout_ms' => 90_000, 'state' => 'absent'],
                    'release');
            }
        }

        return $steps;
    }
}
