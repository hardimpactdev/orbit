<?php

declare(strict_types=1);

use Tests\Support\TimeBudget;

// docs/reference/implementation-loop.md#gateway-test-time-limits
it('restarts the alarm of the per-test limit with the seconds it is given', function (): void {
    // PHPUnit arms the 5-second alarm of phpunit.xml around this test; without a limit (a debugger, a project with none) there is none.
    $armed = pcntl_alarm(0);
    if ($armed === 0) {
        TimeBudget::seconds(12);
        expect(pcntl_alarm(0))->toBe(0);

        return;
    }
    pcntl_alarm($armed);

    TimeBudget::seconds(12);
    $left = pcntl_alarm(0);
    // The test keeps a limit of its own for the rest of its run.
    pcntl_alarm($left);

    expect($armed)->toBeLessThanOrEqual(5)->and($left)->toBeGreaterThan(5)->toBeLessThanOrEqual(12);
});
