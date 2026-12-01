import { z } from "npm:zod@4";
import { type DependencyProject } from "./dependency_project_schema.ts";
import { canonical, sha256 } from "./canonical_json.ts";
import {
    BatchPlanSchema,
    TargetsSchema,
    type UpdateTarget,
} from "./maintenance/batch.ts";

export const ScheduleReceiptSchema = z.object({
    key: z.string(),
    projectId: z.number().int().positive(),
    mode: z.enum(["routine", "detect", "package"]),
    request: z.record(z.string(), z.unknown()),
    attempted: z.boolean(),
    workItem: z.string().regex(/^tg-[1-9]\d*$/).nullable(),
    started: z.boolean(),
    completed: z.boolean(),
    targets: TargetsSchema.optional(),
    findingsRunId: z.string().optional(),
    supersededBy: z.string().optional(),
}).strict();
export type ScheduleReceipt = z.infer<typeof ScheduleReceiptSchema>;
/** Standalone schedule marker line written into every maintenance task brief. */
export function scheduleMarker(key: string): string {
    return `Swamp schedule: ${key}`;
}

/** Matches a maintenance group brief by exact text or its stable Swamp schedule line across brief upgrades. */
export function matchesScheduleBrief(
    brief: unknown,
    key: string,
    expectedBrief?: string,
): boolean {
    if (typeof brief !== "string") return false;
    if (expectedBrief !== undefined && brief === expectedBrief) return true;
    const marker = scheduleMarker(key);
    return brief.split(/\r?\n/).includes(marker);
}

/** Weekly slots use Monday UTC; scheduled and manual invocation share a receipt. */
export function scheduleKey(
    project: number,
    mode: "routine" | "detect",
    now = new Date(),
): string {
    // An inspection is hourly: its first step only compares blob SHAs, so an unchanged Project costs one tree read.
    if (mode === "detect") {
        return `${project}-detect-${now.toISOString().slice(0, 13)}:00`;
    }
    const day = new Date(now);
    day.setUTCDate(day.getUTCDate() - (day.getUTCDay() + 6) % 7);
    return `${project}-${mode}-${day.toISOString().slice(0, 10)}`;
}

/** Typed Orbit handoff requirements; routine no-change and read-only scans need no diff. */
function taskDeliverables(
    project: DependencyProject,
    mode: "routine" | "detect" | "package",
    targets?: UpdateTarget[],
): Record<string, string>[] {
    const deliverables: Record<string, string>[] = [
        ...(mode === "detect" ? [] : [{
            id: "project-check",
            type: "command",
            description:
                "Pass the configured project check in the task checkout.",
            command: project.check,
            directory: ".",
        }]),
        {
            id: mode,
            type: "review",
            description: mode === "detect"
                ? "Record successful Swamp detection reports and worker execution evidence, matching before/after checkout snapshots, and worker departure when the group ends."
                : "Record Swamp maintenance workflow and worker execution evidence, the passed Gateway handoff check, dependency PR or no-change result, and worker departure when the group ends.",
        },
    ];
    if (targets?.length) {
        const locks = [
            ...new Set(
                targets.flatMap((target) =>
                    (target.manager === "composer" ? ["composer.lock"] : [
                        "bun.lock",
                        "package-lock.json",
                        "npm-shrinkwrap.json",
                        "pnpm-lock.yaml",
                    ]).map((name) =>
                        `${target.path === "." ? "" : target.path + "/"}${name}`
                    )
                ),
            ),
        ];
        deliverables.push({
            id: "dependency-lock",
            type: "file",
            description: "Record the selected project batch lockfile changes.",
            path: locks.length === 1 ? locks[0] : `{${locks.join(",")}}`,
            change: "modified",
        });
    }
    return deliverables;
}

export function scheduleReceipt(
    project: DependencyProject,
    mode: "routine" | "detect",
    now = new Date(),
): ScheduleReceipt {
    const key = scheduleKey(project.projectId, mode, now);
    const title = mode === "routine"
        ? "Update dependencies within current constraints"
        : "Detect dependency majors and advisories";
    const brief = [
        "**Problem:**",
        mode === "routine"
            ? "- Project dependencies need routine updates within their declared constraints."
            : "- Project dependencies need a scheduled read-only scan for eligible major updates and security advisories.",
        "",
        "**Expected outcome:**",
        mode === "routine"
            ? "- Apply eligible within-constraint updates using this project's private Swamp extension configuration and shared maintenance extensions, passing the project check."
            : "- Record Swamp detection reports and eligible update findings without modifying the repository.",
        "",
        "**Guardrails:**",
        "- Preserve version constraints and release-age policy.",
        ...(mode === "detect"
            ? [
                "",
                "**Proof:**",
                "- Read-only detection runs no repository mutation; Swamp detection reports and matching before/after checkout snapshots verify the scan.",
            ]
            : []),
        "",
        scheduleMarker(key),
    ].join("\n");
    return {
        key,
        projectId: project.projectId,
        mode,
        attempted: false,
        workItem: null,
        started: false,
        completed: false,
        request: {
            project_id: project.projectId,
            title,
            brief,
            status: "backlog",
            orchestration: "external",
            deliverables: taskDeliverables(project, mode),
        },
    };
}

export const FindingsSchema = z.strictObject({
    schema: z.literal(1),
    key: z.string(),
    projectId: z.number().int().positive(),
    source: z.string(),
    sourceCommit: z.string().regex(/^[a-f0-9]{40}$/).optional(),
    sourceRef: z.string().optional(),
    policyIdentity: z.string().optional(),
    reports: z.array(z.unknown()),
    plans: z.array(BatchPlanSchema),
    targets: z.array(TargetsSchema.element),
    blocked: z.array(BatchPlanSchema.shape.blocked.element),
});
export type Findings = z.infer<typeof FindingsSchema>;
/** Detection stores findings. Only an admitted project batch becomes an Orbit group. */
export function projectFindings(
    project: DependencyProject,
    source: string,
    reports: unknown[],
    plans: unknown[],
): Findings {
    const expected = Number(Boolean(project.worker.composerPaths.length)) +
        Number(Boolean(project.worker.jsPaths.length));
    if (reports.length !== expected || plans.length !== expected) {
        throw new Error(
            "detection is missing an ecosystem report or eligible-target plan",
        );
    }
    const parsed = plans.map((p) => BatchPlanSchema.parse(p));
    const targets = parsed.flatMap((p) => p.targets),
        blocked = parsed.flatMap((p) => p.blocked);
    for (const t of [...targets, ...blocked]) {
        if (
            !project
                .worker[t.manager === "composer" ? "composerPaths" : "jsPaths"]
                .includes(t.path)
        ) throw new Error("detection path is not configured for its ecosystem");
    }
    if (targets.length) TargetsSchema.parse(targets);
    return FindingsSchema.parse({
        schema: 1,
        key: `${project.projectId}-${source}`,
        projectId: project.projectId,
        source,
        reports,
        plans: parsed,
        targets,
        blocked,
    });
}
export async function batchReceipt(
    project: DependencyProject,
    findings: Findings,
): Promise<ScheduleReceipt> {
    TargetsSchema.parse(findings.targets);
    const key = `batch-${await sha256(
        canonical([findings.projectId, findings.source, findings.targets]),
    )}`;
    const title = "Update all eligible dependency majors and advisory fixes";
    // The complete immutable selections stay in Swamp; keep Orbit's task brief under 8000 bytes.
    const brief = [
        "**Problem:**",
        `- Update all eligible dependency majors and advisory fixes for batch ${findings.key} (${findings.targets.length} target(s); ${findings.blocked.length} blocked finding(s) retained).`,
        "",
        "**Expected outcome:**",
        `- Apply the entire admitted Swamp batch in one task copy and one PR. Pass ${project.check}.`,
        "",
        "**Guardrails:**",
        "- Preserve unrelated constraints and release-age policy.",
        "- Gateway owns checks, repair and publication.",
        "",
        `Batch: ${findings.key}`,
        `Targets: ${findings.targets.length}`,
        `Blocked findings retained: ${findings.blocked.length}`,
        `Check: ${project.check}`,
        scheduleMarker(key),
    ].join("\n");
    return {
        key,
        projectId: project.projectId,
        mode: "package",
        attempted: false,
        workItem: null,
        started: false,
        completed: false,
        targets: findings.targets,
        ...(findings.sourceCommit ? { findingsRunId: findings.source } : {}),
        request: {
            project_id: project.projectId,
            title,
            brief,
            status: "backlog",
            orchestration: "external",
            deliverables: taskDeliverables(
                project,
                "package",
                findings.targets,
            ),
        },
    };
}

/** Orbit cancellation is final even when the factory never got past provision. */
export function cleanedCancelledGroup(group: Record<string, unknown>): boolean {
    const noAssistance = (row: Record<string, unknown>) =>
        !row.assistance_requested && !row.assistance_kind &&
        !row.assistance_reason && !row.assistance_question;
    return group.status === "cancelled" &&
        group.taskable_id === null &&
        noAssistance(group) && Array.isArray(group.tasks) &&
        group.tasks.every((task: Record<string, unknown>) =>
            ["completed", "cancelled", "failed"].includes(
                String(task.status),
            ) &&
            noAssistance(task)
        );
}

export const SchedulerIssueSchema = z.object({
    key: z.string(),
    projectId: z.number().int().positive(),
    phase: z.enum(["pending", "active", "finding", "admission"]),
    reason: z.string(),
    status: z.enum(["open", "resolved"]),
}).strict();
export const SchedulerSkipSchema = z.object({
    key: z.string(),
    projectId: z.number().int().positive(),
    mode: z.enum(["routine", "detect"]),
    blocker: z.string(),
    reason: z.string(),
}).strict();

interface SchedulerContext {
    definition: { name: string };
    queryData: (predicate: string, select?: string) => Promise<unknown[]>;
    writeResource: (
        spec: string,
        name: string,
        value: Record<string, unknown>,
    ) => Promise<{ name: string }>;
}

/** A bad row remains visible in Swamp data while other rows keep progressing. */
export async function isolateScheduleRow(
    context: SchedulerContext,
    receipt: Pick<ScheduleReceipt, "key" | "projectId">,
    phase: z.infer<typeof SchedulerIssueSchema>["phase"],
    action: () => Promise<void>,
): Promise<boolean> {
    let reason: string | null = null;
    try {
        await action();
    } catch (error) {
        reason = error instanceof Error ? error.message : String(error);
    }
    const name = `scheduler-issue-${phase}-${receipt.key}`;
    const previous = (await context.queryData(
        `modelName == ${JSON.stringify(context.definition.name)} && name == ${
            JSON.stringify(name)
        }`,
        "attributes",
    ))[0];
    if (reason !== null || previous) {
        const next = SchedulerIssueSchema.parse({
            key: receipt.key,
            projectId: receipt.projectId,
            phase,
            reason: reason ?? (previous as { reason: string }).reason,
            status: reason === null ? "resolved" : "open",
        });
        if (canonical(previous ?? null) !== canonical(next)) {
            await context.writeResource("schedulerIssue", name, next);
        }
    }
    return reason === null;
}
