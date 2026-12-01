<?php

declare(strict_types=1);

namespace App\Domain\Executor;

use InvalidArgumentException;

/**
 * Admits the nftables tables a caller owns, before an order is signed
 * (docs/reference/executor.md#one-nftables-table). The model forwarder owns the first table. The instance
 * egress proxy owns the second. Any other name is refused here, so removal cannot delete it.
 */
final class NftTableAdmission
{
    /** @var list<non-empty-string> */
    public const array Tables = [
        'orbit_ai_router_forwarder',
        'orbit_instance_egress',
    ];

    /** @param  array<string, mixed>  $input */
    public static function admit(string $action, array $input): void
    {
        if ($action !== 'nft.table.ensure' && $action !== 'nft.counter.read') {
            return;
        }
        $table = $input['table'] ?? null;
        if (is_string($table) && in_array($table, self::Tables, true)) {
            return;
        }
        $name = is_string($table) ? $table : '';

        throw new InvalidArgumentException("The caller does not own nftables table [{$name}].");
    }
}
