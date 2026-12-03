<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Models\Operation;
use App\Support\ValidatedData;
use RuntimeException;

/** Builds the private archive phase of a receipt-bound Instance Transfer. */
final class RustInstanceTransferArchive
{
    /**
     * The caller orders this phase after source Process quiescence. The archive is
     * removed on either path once the engine has settled its last reader or writer.
     *
     * @return array<string,array<string,mixed>>
     */
    public static function steps(Operation $operation, string $ownerGroup): array
    {
        $intent = ValidatedData::object($operation->input['direct_transfer']);
        $source = ValidatedData::object($intent['source']);
        $destination = ValidatedData::object($intent['destination']);
        $sourceNode = ValidatedData::integer($intent['source_node_id']);
        $destinationNode = ValidatedData::integer($intent['destination_node_id']);
        if ($sourceNode === $destinationNode || $sourceNode !== $operation->node_id || $operation->id < 1) {
            throw new RuntimeException('instance.transfer_archive_binding_invalid');
        }

        $prefix = '/var/tmp/instance-transfer-'.$operation->id;
        $sourceStage = $prefix.'-source';
        $destinationStage = $prefix.'-destination';
        $sourceArchive = $sourceStage.'/checkout.tar';
        $destinationArchive = $destinationStage.'/checkout.tar';
        $layout = ['source' => ValidatedData::string($source['source'])];
        if (($source['layout'] ?? null) === InstanceSourceLayout::Worktree->value) {
            $layout['common_dir'] = ValidatedData::string($operation->input['common_repository_path']);
        } elseif (($source['layout'] ?? null) !== InstanceSourceLayout::Checkout->value) {
            throw new RuntimeException('instance.transfer_archive_binding_invalid');
        }

        return [
            'read-checkout' => [
                'node' => $sourceNode, 'action' => 'archive.checkout.read', 'transfer' => 'layout', 'input' => $layout,
            ],
            'stage-source-archive' => [
                'node' => $sourceNode, 'action' => 'directory.create.private', 'transfer' => 'stage', 'input' => ['path' => $sourceStage],
            ],
            'stage-destination-archive' => [
                'node' => $destinationNode, 'action' => 'directory.create.private', 'transfer' => 'stage', 'input' => ['path' => $destinationStage],
            ],
            'pack-checkout' => [
                'node' => $sourceNode, 'action' => 'archive.pack', 'transfer' => 'pack', 'budget_ms' => 600_000,
                'input' => [
                    'source' => $layout['source'], 'archive' => $sourceArchive, 'format' => 'tar', 'mode' => '0600',
                    'checkout' => ['environment' => ValidatedData::string($source['environment_relative'])],
                ],
            ],
            'relay-archive' => [
                'node' => 0, 'target' => 'gateway', 'action' => 'archive.relay.private', 'transfer' => 'relay', 'budget_ms' => 900_000,
                'input' => [
                    'source' => self::endpoint($source, $sourceNode, $sourceArchive),
                    'destination' => self::endpoint($destination, $destinationNode, $destinationArchive),
                ],
            ],
            'unpack-checkout' => [
                'node' => $destinationNode, 'action' => 'archive.unpack.new', 'transfer' => 'unpack', 'budget_ms' => 600_000,
                'input' => [
                    'destination' => ValidatedData::string($destination['destination']), 'format' => 'tar',
                    'owner' => ['user' => ValidatedData::string($destination['user']), 'group' => $ownerGroup, 'mode' => '0750'],
                ],
            ],
            'drop-source-archive-stage' => self::discard($sourceNode, $sourceStage, 'stage-source-archive'),
            'drop-destination-archive-stage' => self::discard($destinationNode, $destinationStage, 'stage-destination-archive'),
        ];
    }

    /**
     * @param  array<string,mixed>  $placement
     * @return array{address:string,port:int,user:string,host_key:string,archive:string}
     */
    private static function endpoint(array $placement, int $node, string $path): array
    {
        $execution = ValidatedData::object($placement['ssh_execution']);
        $target = ValidatedData::object($execution['target']);
        $keys = $target['host_keys'] ?? null;
        $host = $target['host'] ?? null;
        if (($target['node_id'] ?? null) !== $node || ! is_array($keys) || count($keys) !== 1
            || ! is_string($keys[0] ?? null) || ! is_string($host) || filter_var($host, FILTER_VALIDATE_IP) === false) {
            throw new RuntimeException('instance.transfer_archive_endpoint_invalid');
        }

        return ['address' => $host, 'port' => ValidatedData::integer($target['port']),
            'user' => ValidatedData::string($target['user']), 'host_key' => $keys[0], 'archive' => $path];
    }

    /** @return array<string,mixed> */
    private static function discard(int $node, string $path, string $observed): array
    {
        return [
            'node' => $node, 'action' => 'directory.discard', 'transfer' => 'discard',
            'identity_from' => $observed, 'cleanup_after' => $observed,
            'input' => ['path' => $path, 'staging' => $path.'-discard'],
        ];
    }
}
