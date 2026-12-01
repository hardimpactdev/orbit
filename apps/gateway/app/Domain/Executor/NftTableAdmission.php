<?php

declare(strict_types=1);

namespace App\Domain\Executor;

use InvalidArgumentException;

/**
 * Admits one nftables table for the caller the order's target already names
 * (docs/reference/executor.md#one-nftables-table). A Node action's target is the Node, or
 * `<node>:<scope>` for one part of it, and that scope is the caller's lock. The model
 * forwarder's scope may sign only its table. The instance egress proxy's scope may sign
 * only its table. Any other target is refused here, so removal cannot delete another table.
 */
final class NftTableAdmission
{
    /**
     * The target scope of each caller, and the one table that scope may sign.
     *
     * @var array<non-empty-string, non-empty-string>
     */
    public const array Tables = [
        'ai-router-forwarder' => 'orbit_ai_router_forwarder',
        'instance-egress' => 'orbit_instance_egress',
    ];

    /** @param  array<string, mixed>  $input */
    public static function admit(string $action, string $node, string $target, array $input): void
    {
        if ($action !== 'nft.table.ensure' && $action !== 'nft.counter.read') {
            return;
        }
        $table = $input['table'] ?? null;
        $owned = self::owned($node, $target);
        if (is_string($table) && $owned !== null && $table === $owned) {
            return;
        }
        $name = is_string($table) ? $table : '';

        throw new InvalidArgumentException("The caller does not own nftables table [{$name}].");
    }

    private static function owned(string $node, string $target): ?string
    {
        $prefix = $node.':';
        if ($node === '' || ! str_starts_with($target, $prefix)) {
            return null;
        }

        return self::Tables[substr($target, strlen($prefix))] ?? null;
    }
}
