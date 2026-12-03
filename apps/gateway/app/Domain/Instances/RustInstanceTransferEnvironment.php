<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Infrastructure\Engine\EngineBus;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use RuntimeException;

/** Freezes the destination environment digest and delivers its bytes only to that Node. */
final readonly class RustInstanceTransferEnvironment
{
    private const string Group = 'orbit-env';

    public function __construct(private NativeInstanceTransferIntent $intent, private EngineBus $bus) {}

    public function digest(Operation $operation, Instance $instance): string
    {
        return hash('sha256', $this->intent->renderDestinationEnvironment($operation, $instance));
    }

    /** @return array<string,array<string,mixed>> */
    public static function steps(Operation $operation, string $digest): array
    {
        $intent = ValidatedData::object($operation->input['direct_transfer']);
        $destination = ValidatedData::object($intent['destination']);
        $node = ValidatedData::integer($intent['destination_node_id']);
        $path = ValidatedData::string($destination['environment']);
        $checkout = ValidatedData::string($destination['destination']);
        if (! str_starts_with($path, $checkout.'/') || preg_match('/\A[a-f0-9]{64}\z/', $digest) !== 1) {
            throw new RuntimeException('instance.transfer_environment_binding_invalid');
        }

        return [
            'read-unpacked-checkout' => [
                'node' => $node, 'action' => 'directory.read', 'transfer' => 'destination',
                'input' => ['path' => $checkout], 'expect' => ['state' => 'present'],
            ],
            'ensure-environment-group' => [
                'node' => $node, 'action' => 'account.ensure',
                'input' => ['state' => 'group', 'group' => self::Group, 'presence' => 'present'],
            ],
            'write-environment' => [
                'node' => $node, 'action' => 'file.create_if_absent',
                'input' => ['path' => $path, 'content' => ['blob' => ['sha256' => $digest]],
                    'owner' => ['user' => ValidatedData::string($destination['user']), 'group' => self::Group, 'mode' => '0640']],
            ],
            'read-environment' => [
                'node' => $node, 'action' => 'file.read', 'input' => ['path' => $path],
                'expect' => ['state' => 'present', 'type' => 'file', 'mode' => '0640', 'sha256' => $digest],
            ],
        ];
    }

    public function publish(Operation $operation, Instance $instance, string $digest): void
    {
        $node = ValidatedData::integer(data_get($operation->input, 'direct_transfer.destination_node_id'));
        $bytes = $this->intent->renderDestinationEnvironment($operation, $instance);
        if (hash('sha256', $bytes) !== $digest || $this->bus->putContent($node, $bytes)['sha256'] !== $digest) {
            throw new RuntimeException('instance.transfer_environment_binding_invalid');
        }
    }
}
