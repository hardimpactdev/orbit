<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Models\Operation;

/**
 * A kind with two plans, chosen per Project while it moves to composed primitives (ADR 0271 row 2;
 * docs/reference/gateway-engine.md#which-kinds-run-on-the-engine): `composed` or `predating`, main's steps unchanged. Admission
 * stores the plan in the Operation's input (`EngineKinds::bindPlan`), and the kind's steps read only the stored plan
 * (`EngineKinds::planOf`). Deleted with the last predating plan.
 */
interface EnginePlans
{
    /**
     * The kinds whose plan a Project chooses (`projects.engine_composed`). `EngineKinds::Composable` gathers every flow's.
     *
     * @var list<string>
     */
    public const array Composable = [];

    /** The plan admission binds: `EngineKinds::plan()` with the kind's own conditions and composed steps. */
    public function plan(Operation $operation): string;
}
