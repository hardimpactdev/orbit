<?php

declare(strict_types=1);

use App\Infrastructure\MachineSoftware\RecipeLoader;

/**
 * Compares two Debian versions as dpkg does (epoch, upstream version, revision; `~` sorts before everything, letters before
 * other characters): below zero when $a is older than $b, zero when equal, above zero when newer.
 */
function debianVersionCompare(string $a, string $b): int
{
    $split = static function (string $version): array {
        $epoch = 0;
        if (str_contains($version, ':')) {
            [$epochText, $version] = explode(':', $version, 2);
            $epoch = (int) $epochText;
        }
        $dash = strrpos($version, '-');

        return $dash === false ? [$epoch, $version, '0'] : [$epoch, substr($version, 0, $dash), substr($version, $dash + 1)];
    };
    $order = static fn (string $char): int => match (true) {
        $char === '~' => -1,
        $char === '' => 0,
        ctype_alpha($char) => ord($char),
        default => ord($char) + 256,
    };
    $part = static function (string $x, string $y) use ($order): int {
        while ($x !== '' || $y !== '') {
            preg_match('/^[^0-9]*/', $x, $xs);
            preg_match('/^[^0-9]*/', $y, $ys);
            $x = substr($x, strlen($xs[0]));
            $y = substr($y, strlen($ys[0]));
            for ($i = 0; $i < max(strlen($xs[0]), strlen($ys[0])); $i++) {
                $difference = $order($xs[0][$i] ?? '') - $order($ys[0][$i] ?? '');
                if ($difference !== 0) {
                    return $difference;
                }
            }
            preg_match('/^[0-9]*/', $x, $xd);
            preg_match('/^[0-9]*/', $y, $yd);
            $x = substr($x, strlen($xd[0]));
            $y = substr($y, strlen($yd[0]));
            $difference = (int) $xd[0] <=> (int) $yd[0];
            if ($difference !== 0) {
                return $difference;
            }
        }

        return 0;
    };
    [$ae, $au, $ar] = $split($a);
    [$be, $bu, $br] = $split($b);

    return ($ae <=> $be) ?: ($part($au, $bu) ?: $part($ar, $br));
}

it('compares Debian versions as dpkg does', function (string $older, string $newer): void {
    expect(debianVersionCompare($older, $newer))->toBeLessThan(0)
        ->and(debianVersionCompare($newer, $older))->toBeGreaterThan(0)
        ->and(debianVersionCompare($newer, $newer))->toBe(0);
})->with([
    ['3.46.1-9ubuntu0.3', '3.46.1-9ubuntu0.5'],
    ['2.4.131-1', '2.4.134-3~ubuntu0.26.04.1'],
    ['1.0~rc1-1', '1.0-1'],
    ['1:10.2p1-2ubuntu3.8', '9:1.0-1'],
]);

// unattended-upgrades installs Ubuntu -security updates on every Node, the recipe pins included only once the package is held.
// A Node that gains a pinned package later (sabre took the app-dev role, and with it sqlite3, on 2026-12-04) already has its
// lockstep library at the newer security version, and apt cannot install a pin whose exact-version dependency is older than that:
// node:converge 55211 failed with rc 100. These are the security versions fleet Nodes held on 2026-12-06; a pin below them is
// uninstallable there. A floor, not the live pin, so later snapshot bumps keep this test green.
it('pins no Ubuntu package below the security version fleet Nodes already run', function (string $tool, string $floor): void {
    $recipe = new RecipeLoader()->load();

    expect(debianVersionCompare($recipe->tools[$tool]->version, $floor))->toBeGreaterThanOrEqual(0,
        "Tool [{$tool}] pins [{$recipe->tools[$tool]->version}], below the security version [{$floor}] that fleet Nodes run.");
})->with([
    'sqlite3 beside libsqlite3-0 3.46.1-9ubuntu0.5' => ['sqlite3', '3.46.1-9ubuntu0.5'],
    'openssl beside libssl3t64 3.5.5-1ubuntu3.8' => ['openssl', '3.5.5-1ubuntu3.8'],
]);
