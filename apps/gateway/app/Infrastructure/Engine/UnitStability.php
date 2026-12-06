<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

/**
 * Proves that a started or restarted service keeps running. A service that exits at once while `Restart=` is set reads `active`
 * right after its start, so one read cannot prove it. The first read captures the restart count; the second reads again at least
 * `DelayMs` after it and must see `active` with the same count.
 *
 * Put every first read before the second reads of a plan: each second read waits only for what is left of the delay after its own
 * first read, so several units wait about `DelayMs` in total.
 */
final class UnitStability
{
    public const int DelayMs = 10_000;

    public const string Feature = 'systemd.unit.read_stability';

    public const string GuestFeature = 'systemd.unit.read_stability_at';

    /**
     * @param  array<string,mixed>  $input  the read's `unit`, `budget_ms` and, for a guest, `at`
     * @param  array<string,mixed>  $extra  more step fields, such as `node`
     * @return array<string,mixed>
     */
    public static function first(array $input, array $extra = []): array
    {
        return [...$extra, ...self::read($input), 'capture' => true];
    }

    /**
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>  $extra
     * @return array<string,mixed>
     */
    public static function second(string $first, array $input, array $extra = []): array
    {
        return [...$extra, ...self::read($input), 'delay_after' => $first, 'delay_ms' => self::DelayMs,
            'expect_from' => ['step' => $first, 'field' => 'n_restarts']];
    }

    /**
     * The executor feature a step needs, if it is a stability read.
     *
     * @param  array<string,mixed>  $spec
     * @return list<string>
     */
    public static function features(array $spec): array
    {
        $input = $spec['input'] ?? null;
        if (($spec['action'] ?? null) !== 'systemd.unit.read' || ! is_array($input) || ($input['stability'] ?? null) !== true) {
            return [];
        }

        return [isset($input['at']) ? self::GuestFeature : self::Feature];
    }

    /**
     * @param  array<string,mixed>  $input
     * @return array<string,mixed>
     */
    private static function read(array $input): array
    {
        return ['action' => 'systemd.unit.read', 'input' => [...$input, 'stability' => true], 'expect' => ['active_state' => 'active']];
    }
}
