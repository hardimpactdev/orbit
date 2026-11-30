<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Models\Operation;

/**
 * A kind with a Node step that polls: after each receipt the flow decides whether the step's order is sent again, and when
 * (docs/reference/gateway-engine.md#repeated-steps). The engine keeps that time on the step and schedules its deadline, so each
 * poll is one order and no process waits between two. The step's budget runs from its first send, so it bounds every repeat;
 * the flow owns any shorter deadline it polls to. While it waits, the step keeps its last answer as its output, so the next
 * order's input can follow from it. Only a read repeats: a read-only primitive runs outside the executor's
 * journal, so a resend of the same step reads again.
 */
interface EngineRepeat
{
    /**
     * The time, in ms, at which the Node step `$step` is sent again after the receipt `$line` that just settled it; null when the
     * receipt settles the step as recorded.
     *
     * @param  array<string, mixed>  $line
     */
    public function againAtMs(Operation $operation, string $step, array $line, EngineRun $run): ?int;
}
