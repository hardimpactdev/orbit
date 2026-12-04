<?php

declare(strict_types=1);

namespace App\Domain\Operations;

final class RustGatewayRouting
{
    /** @return list<string> */
    public static function enabledFamilies(): array
    {
        return self::names(config()->string('orbit.rust_families'));
    }

    public static function socket(string $family): string
    {
        return in_array($family, self::enabledFamilies(), true) ? config()->string('orbit.rust_socket') : '';
    }

    public static function excludes(string $kind): bool
    {
        return in_array($kind, self::names(config()->string('orbit.rust_excluded_operations')), true);
    }

    /** @return list<string> */
    private static function names(string $value): array
    {
        return array_values(array_filter(array_map(trim(...), explode(',', $value)), static fn (string $name): bool => $name !== ''));
    }
}
