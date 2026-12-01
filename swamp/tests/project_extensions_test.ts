import {
    assertEquals,
    assertStringIncludes,
    assertThrows,
} from "jsr:@std/assert@1.0.19";
import { projectById } from "./_support/projects.ts";
import {
    batchReceipt,
    cleanedCancelledGroup,
    matchesScheduleBrief,
    projectFindings,
    scheduleKey,
    scheduleReceipt,
} from "../extensions/behaviors/_lib/project_schedule.ts";
import { type DependencyProject } from "../extensions/behaviors/_lib/dependency_project_schema.ts";
const original: DependencyProject = JSON.parse(
    await Deno.readTextFile(
        new URL(
            "./fixtures/project-extensions/nckrtl-com.json",
            import.meta.url,
        ),
    ),
);
const reports = JSON.parse(
    await Deno.readTextFile(
        new URL(
            "./fixtures/project-extensions/detection.json",
            import.meta.url,
        ),
    ),
);

Deno.test("the data file holds the recorded Project 20 configuration", () => {
    assertEquals(projectById(20), original);
});

Deno.test("weekly slots cross year boundaries and hourly inspection stays separate", () => {
    assertEquals(
        scheduleKey(20, "routine", new Date("2027-01-03T23:59:59Z")),
        "20-routine-2026-12-28",
    );
    assertEquals(
        scheduleKey(20, "routine", new Date("2027-01-04T00:00:00Z")),
        "20-routine-2027-01-04",
    );
    assertEquals(
        scheduleKey(20, "detect", new Date("2027-01-03T23:59:59Z")),
        "20-detect-2027-01-03T23:00",
    );
});
Deno.test("schedule brief matching accepts exact and legacy briefs carrying the same schedule key", () => {
    const desired = scheduleReceipt(
        original,
        "routine",
        new Date("2026-11-01T04:00:00Z"),
    );
    const legacyBrief =
        "Update dependencies within current constraints. Use this project's private Swamp extension configuration and shared maintenance extensions. Preserve version constraints and release-age policy.\n\nSwamp schedule: 20-routine-2026-10-26";
    assertEquals(
        matchesScheduleBrief(
            desired.request.brief,
            desired.key,
            String(desired.request.brief),
        ),
        true,
    );
    assertEquals(
        matchesScheduleBrief(
            legacyBrief,
            desired.key,
            String(desired.request.brief),
        ),
        true,
    );
    assertEquals(
        matchesScheduleBrief(
            legacyBrief.replace("2026-10-26", "2026-10-19"),
            desired.key,
            String(desired.request.brief),
        ),
        false,
    );
    assertEquals(
        matchesScheduleBrief(
            `${legacyBrief}-extra`,
            desired.key,
            String(desired.request.brief),
        ),
        false,
    );
    assertEquals(
        matchesScheduleBrief(null, desired.key, String(desired.request.brief)),
        false,
    );
});
Deno.test("project findings retain reports and blocked reasons and create one deterministic whole batch receipt", async () => {
    const plans = reports.map((
        r: {
            candidates: {
                path: string;
                manager: string;
                package: string;
                latest?: string;
                advisories: { id: string; url: string }[];
            }[];
        },
    ) => ({
        schema: 1,
        targets: r.candidates.filter((c) => c.latest).map((c) => ({
            path: c.path,
            manager: c.manager,
            package: c.package,
            version: c.latest,
            purpose: c.advisories.length ? "security" : "major",
            advisories: c.advisories.map((a) => a.id),
            advisoryUrls: c.advisories.map((a) => a.url),
        })),
        blocked: [],
    }));
    const findings = await projectFindings(original, "source", reports, plans);
    const receipt = await batchReceipt(original, findings);
    assertEquals(receipt.targets?.length, 2);
    // A task with no subtask holds its own deliverables.
    assertEquals(receipt.request.tasks, undefined);
    assertEquals((receipt.request.deliverables as unknown[]).length > 0, true);
    assertStringIncludes(
        String(receipt.request.brief),
        "Apply the entire admitted Swamp batch in one task copy and one PR.",
    );
    assertEquals(await batchReceipt(original, findings), receipt);
    assertThrows(
        () => projectFindings(original, "source", [], plans),
        Error,
        "missing an ecosystem",
    );
    assertThrows(
        () =>
            projectFindings(original, "source", reports, [{
                schema: 1,
                targets: [{ ...plans[0].targets[0], path: "outside" }],
                blocked: [],
            }, plans[1]]),
        Error,
        "not configured",
    );
});

Deno.test("cancelled schedule cleanup requires ended children, no assistance and no bound copy", () => {
    const clean = {
        status: "cancelled",
        taskable_id: null,
        tasks: [{ status: "cancelled" }],
    };
    assertEquals(cleanedCancelledGroup(clean), true);
    for (
        const changes of [
            { status: "failed" },
            { taskable_id: 7 },
            { assistance_requested: true },
            { assistance_reason: "Review cancellation" },
            { tasks: [{ status: "running" }] },
            { tasks: [{ status: "cancelled", assistance_requested: true }] },
        ]
    ) assertEquals(cleanedCancelledGroup({ ...clean, ...changes }), false);
});
