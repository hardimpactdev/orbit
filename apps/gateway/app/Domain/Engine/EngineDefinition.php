<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Models\Operation;

/**
 * What one Operation kind contributes to the state machine (ADR 0271; docs/reference/gateway-engine.md): its steps, each
 * step's typed input, its Gateway steps, and its end. Orbit's knowledge stays here, in PHP; the executor only runs
 * primitives.
 */
interface EngineDefinition
{
    /**
     * The kinds this flow runs, each bound to the flow's class. `EngineKinds::Definitions` gathers every flow's.
     *
     * @var array<string, class-string<EngineDefinition>>
     */
    public const array Binding = [];

    /**
     * The kinds this flow runs only on the engine, as part of another kind's flow, each with that kind: it is on whenever that
     * kind is. `EngineKinds::Follows` gathers every flow's.
     *
     * @var array<string, string>
     */
    public const array Follows = [];

    /**
     * Whether the kind's target stays fenced until each sent step's terminal receipt: no budget fails a sent step, no expiry
     * ends the Operation, and a lost receipt is sent again under the same step ID, so the executor's journal repeats the stored
     * result (`Engine::receiptBound`).
     */
    public const bool ReceiptBound = false;

    /**
     * Actions the kind no longer sends, with the code a step bound to one ends with, or `[field => [value => code]]` by the
     * Operation's intent (`Engine::retire`).
     *
     * @var array<string, string|array<string, array<string, string>>>
     */
    public const array RetiredActions = [];

    /**
     * Whether a retired step that was published before its release keeps its fence: it is never resent, and only its own receipt
     * or its drain time, its first order's expiry plus its budget, ends it (`Engine::retire`). Otherwise a retired step fails
     * while pending or sent.
     */
    public const bool DrainsRetired = false;

    /**
     * The one successful receipt status of each fenced action the flow sends, unless its step names another
     * (`StepSpec::success`). The engine gathers every flow's; flows that send one action agree on it.
     *
     * @var array<string, string>
     */
    public const array FencedSuccess = [];

    /**
     * The Operation's steps, from its admitted intent.
     *
     * @return list<StepSpec>
     */
    public function steps(Operation $operation): array;

    /**
     * A Node step's typed input, computed when the step is sent from the intent and the results of earlier steps.
     *
     * @return array<string, mixed>
     */
    public function input(Operation $operation, string $step, EngineRun $run): array;

    /** Runs a Gateway step and returns its output. A thrown exception fails the step. */
    public function local(Operation $operation, string $step, EngineRun $run): string;

    /** Records the Operation's end through the kind's own projection. */
    public function finish(Operation $operation, EngineRun $run): void;
}
