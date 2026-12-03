<?php

declare(strict_types=1);

use App\Domain\Instances\RustInstanceFinalize;

it('changes only the first machine host line', function (): void {
    $original = "127.0.0.1 localhost\n  127.0.1.1 old current\n127.0.1.1 duplicate\n# private\n192.0.2.1 tool\n";

    expect(RustInstanceFinalize::hosts($original, 'new.project', 'instance-7'))
        ->toBe("127.0.0.1 localhost\n127.0.1.1\tnew.project new instance-7\n127.0.1.1 duplicate\n# private\n192.0.2.1 tool\n");
});

it('adds a machine host line with each identity once', function (): void {
    expect(RustInstanceFinalize::hosts("127.0.0.1 localhost\n", 'short', 'short'))
        ->toBe("127.0.1.1\tshort\n127.0.0.1 localhost\n");
});
