import { queryOptions } from "@tanstack/react-query";
import type { components } from "./schema";
import { apiEnvelope, get } from "./client";
import type { AgentThread } from "../tasks/agent-stream";

type LineChanges = { lines_added?: number | null; lines_deleted?: number | null };
export type Task = Omit<Required<components["schemas"]["Task"]>, keyof LineChanges> & LineChanges;
export type TaskGroup = Omit<
    Required<components["schemas"]["TaskGroup"]>,
    "subtasks" | "work" | "work_review" | "project_code" | keyof LineChanges
> &
    LineChanges & {
        subtasks: Task[];
        /** The work of a task with no subtask: its deliverables, latest check and implementer. Null for a task with subtasks. */
        work: Task | null;
        /** Where the work's review stands, from Orbit's records. Null for a task with subtasks. */
        work_review: TaskWorkReview | null;
        project_code?: string;
    };
/** One deliverable, as `task:create` takes it: a file change, a command that passes, or an item the reviewer confirms. */
export type TaskDeliverable = {
    id: string;
    type: "file" | "command" | "review";
    description: string;
    path?: string;
    change?: string;
    command?: string;
    directory?: string;
    /** A command that must fail on the start commit and pass on the working tree, with the paths its check uses. */
    fails_on_base?: boolean;
    paths?: string[];
};
export type TaskWorkReview = "reviewing" | "approved" | "not_approved";

export const taskWorkReviewLabels: Record<TaskWorkReview, string> = {
    reviewing: "In review",
    approved: "Approved",
    not_approved: "Not approved",
};

export type TaskColumn = "Backlog" | "Todo" | "In progress" | "Done";
export type TaskCheck = components["schemas"]["TaskCheck"];
export type TaskComment = Required<components["schemas"]["TaskComment"]>;

type Assistance = Pick<Task, "assistance_requested" | "assistance_kind" | "assistance_question">;

/** Only open assistance requests get a mark; a missing kind is a legacy failure. */
export function taskAssistanceLabel(task: Assistance): string | null {
    if (!task.assistance_requested) return null;
    return task.assistance_kind === "direction" ? "Needs your direction" : "Needs attention";
}

/** A resolved request must not keep leading the page with its old question. */
export function taskDirectionQuestion(task: Assistance): string | null {
    return task.assistance_requested && task.assistance_kind === "direction"
        ? task.assistance_question
        : null;
}

export function taskIdentity(id: number, projectCode?: string): string {
    return projectCode ? `${projectCode}-${id}` : `#${id}`;
}

export function taskColumn(status: TaskGroup["status"] | Task["status"]): TaskColumn {
    if (status === "backlog") return "Backlog";
    if (status === "todo") return "Todo";
    if (["completed", "failed", "cancelled"].includes(status)) return "Done";
    return "In progress";
}

/** Added and deleted lines across subtasks. Subtasks without a split diff are skipped. */
export function accumulatedLineChanges(tasks: readonly LineChanges[]): {
    lines_added: number;
    lines_deleted: number;
} | null {
    let added = 0;
    let deleted = 0;
    let found = false;
    for (const task of tasks) {
        if (typeof task.lines_added !== "number" || typeof task.lines_deleted !== "number")
            continue;
        found = true;
        added += task.lines_added;
        deleted += task.lines_deleted;
    }
    return found ? { lines_added: added, lines_deleted: deleted } : null;
}

/** How many nested tasks have finished successfully, of the group's total. */
export function completedSubtaskProgress(tasks: readonly Task[]): {
    completed: number;
    total: number;
} {
    return {
        completed: tasks.filter((task) => task.status === "completed").length,
        total: tasks.length,
    };
}

export function formatTokens(value: number | null | undefined): string | null {
    if (value === null || value === undefined) return null;

    return value.toLocaleString("en-US");
}

const compactUnits = ["", "K", "M", "B", "T"] as const;

/** Compact count for card chrome: significand at most 5 characters, then K/M/B. */
export function formatCompactCount(value: number | null | undefined): string | null {
    if (value == null || !Number.isFinite(value) || value < 0) return null;

    let scaled = value;
    let unit = 0;
    while (scaled >= 1000 && unit < compactUnits.length - 1) {
        scaled /= 1000;
        unit += 1;
    }

    if (unit === 0) return String(Math.round(value));

    const decimalsFor = (amount: number) => (amount < 10 ? 3 : amount < 100 ? 2 : 1);
    let decimals = decimalsFor(scaled);
    let rounded = Number(scaled.toFixed(decimals));
    if (rounded >= 1000 && unit < compactUnits.length - 1) {
        unit += 1;
        rounded /= 1000;
        decimals = decimalsFor(rounded);
        rounded = Number(rounded.toFixed(decimals));
    }

    const significand = rounded
        .toFixed(decimals)
        .replace(/(\.\d*?)0+$/, "$1")
        .replace(/\.$/, "");

    return `${significand}${compactUnits[unit]}`;
}

export function formatLineDiff(value: number | null | undefined): string | null {
    if (value === null || value === undefined) return null;

    return value.toLocaleString("en-US");
}

/** Signed added/deleted line changes, compact by default. */
export function formatSignedLineChanges(
    added: number | null | undefined,
    deleted: number | null | undefined,
    format: (value: number | null | undefined) => string | null = formatCompactCount,
): string | null {
    const plus = format(added);
    const minus = format(deleted);
    if (plus === null || minus === null) return null;

    return `+${plus} −${minus}`;
}

export function formatDurationMs(value: number | null | undefined): string | null {
    if (value === null || value === undefined) return null;
    if (value < 1000) return `${value}ms`;

    const totalSeconds = Math.floor(value / 1000);
    const hours = Math.floor(totalSeconds / 3600);
    const minutes = Math.floor((totalSeconds % 3600) / 60);
    const seconds = totalSeconds % 60;
    const parts = [
        hours > 0 ? `${hours}h` : null,
        minutes > 0 ? `${minutes}m` : null,
        hours === 0 && (seconds > 0 || minutes === 0) ? `${seconds}s` : null,
    ].filter((part): part is string => part !== null);

    return parts.join(" ");
}

const activeStatuses: ReadonlySet<TaskGroup["status"]> = new Set([
    "reserved",
    "running",
    "reviewing",
    "settling",
    "waiting_for_review",
]);

/** Whether a group's status is active, as the Gateway's `TaskGroupStatus::isActive()` defines it. */
export function isActiveTaskGroup(status: TaskGroup["status"]): boolean {
    return activeStatuses.has(status);
}

/**
 * A group's duration at `now`. The Gateway computes an active group's duration when it answers, so
 * the page adds the time since that response (`fetchedAt`, the query's `dataUpdatedAt`) and the
 * duration counts forward between refetches. A finished group's duration is final.
 */
export function liveDurationMs(
    group: Pick<TaskGroup, "status" | "duration_ms">,
    fetchedAt: number,
    now: number,
): number | null {
    if (group.duration_ms == null) return null;
    if (!isActiveTaskGroup(group.status) || !(fetchedAt > 0)) return group.duration_ms;

    return group.duration_ms + Math.max(0, now - fetchedAt);
}

export const taskStatusLabels: Record<TaskGroup["status"], string> = {
    backlog: "Being prepared",
    todo: "Waiting for capacity",
    reserved: "Preparing workspace",
    running: "Running",
    reviewing: "In review",
    settling: "Awaiting completion",
    waiting_for_review: "Waiting for review",
    completed: "Completed",
    failed: "Failed",
    cancelled: "Cancelled",
};

/** Task groups shown on an Instance's board and counted in its navigation. */
export function tasksForInstance(groups: readonly TaskGroup[], instanceId: number): TaskGroup[] {
    return groups.filter(
        (group) => group.taskable_type === "instance" && group.taskable_id === instanceId,
    );
}

// Task events refetch these queries while realtime is live, so they carry no refetchInterval of
// their own. Every caller passes `useTaskPoll()`: every 30 s while realtime is down, and every
// 5 minutes while it is live, as a safety net for a lost notice.

/** The largest page the Gateway serves. The board, the navigation count and the Instance tab need every group. */
export const taskGroupPage = 100;

/** Every task group, newest first: the Gateway pages the list, so this follows `next_cursor` to the last page. */
export async function allTaskGroups(): Promise<TaskGroup[]> {
    const groups: TaskGroup[] = [];
    let path: string = `/api/v1/tasks?limit=${taskGroupPage}`;

    for (;;) {
        const page = await apiEnvelope<TaskGroup[]>("GET", path);
        groups.push(...page.data);
        const cursor = page.meta?.next_cursor;
        if (!cursor) {
            return groups;
        }
        path = `/api/v1/tasks?limit=${taskGroupPage}&cursor=${encodeURIComponent(cursor)}`;
    }
}

export const taskGroupsQuery = queryOptions({
    queryKey: ["tasks"],
    queryFn: allTaskGroups,
    retry: false,
});

export const taskGroupQuery = (id: string) =>
    queryOptions({
        queryKey: ["tasks", id],
        queryFn: () => get<TaskGroup>(`/api/v1/tasks/${encodeURIComponent(id)}`),
        retry: false,
    });

/**
 * Agent threads of a task group. The key sits under the group, so invalidating the group's whole
 * key refreshes them; a `task_group.updated` event refetches the group's own key only.
 */
export const taskAgentsQuery = (groupId: number) =>
    queryOptions({
        queryKey: ["tasks", String(groupId), "agents"],
        queryFn: () => get<AgentThread[]>(`/api/v1/tasks/${groupId}/agents`),
        retry: false,
    });

/**
 * Comments and turn receipts on a task with no subtask, newest first: the task's own and its work's. Its key names the work, so a
 * comment event of either owner refetches it (realtime/apply.ts).
 */
export const taskWorkCommentsQuery = (groupId: number) =>
    queryOptions({
        queryKey: ["tasks", String(groupId), "work", "comments"],
        queryFn: () => get<TaskComment[]>(`/api/v1/tasks/${groupId}/comments`),
        retry: false,
    });

/** Comments and turn receipts on one task, newest first. */
export const taskCommentsQuery = (groupId: number, taskId: number) =>
    queryOptions({
        queryKey: ["tasks", String(groupId), "tasks", String(taskId), "comments"],
        queryFn: () => get<TaskComment[]>(`/api/v1/tasks/${taskId}/comments`),
        retry: false,
    });

export const taskCommentTypeLabels: Record<string, string> = {
    ready_for_review: "Ready for review",
    changes_requested: "Changes requested",
    approved: "Approved",
    blocked: "Blocked",
    assistance_requested: "Assistance requested",
    resolution: "Resolution",
    question_closed: "Question closed",
};

/** The short label for a comment type; an unknown type reads as itself. */
export function taskCommentTypeLabel(type: string): string {
    return taskCommentTypeLabels[type] ?? type.replaceAll("_", " ");
}

/** How long ago a moment was, in the largest whole unit: "just now", "5m ago", "3h ago", "2d ago". */
export function formatRelativeTime(at: string | null | undefined, now: number): string | null {
    if (!at) return null;
    const time = Date.parse(at);
    if (!Number.isFinite(time)) return null;
    const minutes = Math.floor(Math.max(0, now - time) / 60_000);
    if (minutes < 1) return "just now";
    if (minutes < 60) return `${minutes}m ago`;
    const hours = Math.floor(minutes / 60);
    if (hours < 24) return `${hours}h ago`;
    return `${Math.floor(hours / 24)}d ago`;
}

/** A check's run time: until it finished, or until now while it runs. */
export function checkDurationMs(check: TaskCheck, now: number): number | null {
    const started = Date.parse(check.started_at ?? "");
    if (!Number.isFinite(started)) return null;
    const finished = check.finished_at
        ? Date.parse(check.finished_at)
        : check.status === "running"
          ? now
          : Number.NaN;
    return Number.isFinite(finished) ? Math.max(0, finished - started) : null;
}

export function formatCardDuration(value: number | null | undefined): string | null {
    if (value == null || !Number.isFinite(value) || value < 0) return null;
    const minutes = Math.floor(value / 60_000);
    if (minutes < 1) return "<1m";
    const hours = Math.floor(minutes / 60);
    return hours ? `${hours}h${minutes % 60 ? ` ${minutes % 60}m` : ""}` : `${minutes}m`;
}

type ResolvedAgentValue = { value: string; source: string };
type ResolvedAgentRole = {
    provider: ResolvedAgentValue;
    model: ResolvedAgentValue;
    effort: ResolvedAgentValue;
};

function isResolvedAgentValue(value: unknown): value is ResolvedAgentValue {
    return (
        typeof value === "object" &&
        value !== null &&
        typeof (value as { value?: unknown }).value === "string" &&
        typeof (value as { source?: unknown }).source === "string"
    );
}

function isResolvedAgentRole(value: unknown): value is ResolvedAgentRole {
    if (typeof value !== "object" || value === null) return false;
    const role = value as Record<string, unknown>;
    return (
        isResolvedAgentValue(role.provider) &&
        isResolvedAgentValue(role.model) &&
        isResolvedAgentValue(role.effort)
    );
}

/** One role's resolved copy turn agent, as the CLI renders it: `claude / claude-opus-5-5 / high (group)`. */
export function formatResolvedAgent(
    agents: TaskGroup["resolved_agents"] | null | undefined,
    role: "implementer" | "reviewer",
): string | null {
    if (typeof agents !== "object" || agents === null) return null;
    const entry = (agents as Record<string, unknown>)[role];
    if (!isResolvedAgentRole(entry)) return null;
    const sources = new Set([entry.provider.source, entry.model.source, entry.effort.source]);
    const origin =
        sources.size === 1
            ? entry.provider.source
            : `${entry.provider.source} / ${entry.model.source} / ${entry.effort.source}`;
    return `${entry.provider.value} / ${entry.model.value} / ${entry.effort.value} (${origin})`;
}
