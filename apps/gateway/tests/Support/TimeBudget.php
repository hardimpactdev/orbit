<?php

declare(strict_types=1);

namespace Tests\Support;

/**
 * An explicit time budget for a test whose cost is its subject: a fixture of 5,000 commits, seven container creates in one test, or a
 * Git read that sleeps its Node's round-trip latency. PHPUnit gives such a test more than the 5 s default through a size, `#[Medium]`
 * (10 s) or `#[Large]` (60 s), but a size is a class attribute that a Pest file cannot put on its generated class, and the group
 * names `medium` and `large` are refused as sizes on a test. This restarts the alarm that the per-test limit armed.
 *
 * Use it only after the avoidable cost is gone (a migration in the test, a process that boots only to migrate); a budget on a test
 * that has such a cost hides it. Name the measured cost beside the call.
 */
final class TimeBudget
{
    /** The seconds the test may take from this call; a no-op when no per-test limit is armed, such as under a debugger. */
    public static function seconds(int $seconds): void
    {
        if (! function_exists('pcntl_alarm') || pcntl_alarm(0) === 0) {
            return;
        }
        pcntl_alarm($seconds);
    }
}
