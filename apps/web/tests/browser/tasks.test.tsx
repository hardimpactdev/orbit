import { queryClient } from "../../src/api/queryClient";
import { expect, it } from "vite-plus/test";
import { page, userEvent } from "vite-plus/test/browser";
import type { Transport } from "../../src/api/client";
import type { TaskGroup } from "../../src/api/tasks";
import { openApp, pane } from "./app";
import { screenText } from "./screen";

function group(id: number, status: TaskGroup["status"]): TaskGroup {
    return {
        id,
        parent_id: null,
        project_id: 999,
        orchestration: "external",
        mode: "automatic",
        capacity_wait_reason: null,
        current_recipe: false,
        review: "manual",
        vm_power: null,
        preview: false,
        review_and_merge: null,
        pr_mode: null,
        pr_mode_source: null,
        issue: null,
        publication: null,
        last_activity_at: null,
        deployed_at: null,
        pr_opened_at: null,
        todo_readiness:
            status === "backlog"
                ? {
                      ready: true,
                      issues: [],
                      warnings: [
                          {
                              code: "brief.vague_outcome",
                              message: "Expected outcome contains open-ended hedging.",
                          },
                      ],
                  }
                : null,
        preview_url: null,
        project: "example-project",
        project_code: "EXA",
        title: `Feature ${id}`,
        brief: "Deliver the requested feature.\nKeep its existing behavior.",
        status,
        taskable_type: null,
        taskable_id: null,
        reviewer_agent_thread_id: null,
        pr_url: null,
        watched_pr_url: null,
        watched_pr_number: null,
        watched_pr_state: null,
        assistance_requested: false,
        assistance_kind: null,
        assistance_question: null,
        assistance_reason: null,
        implementer_provider: null,
        implementer_model: null,
        implementer_effort: null,
        reviewer_provider: null,
        reviewer_model: null,
        reviewer_effort: null,
        resolved_agents: {
            implementer: {
                provider: { value: "claude", source: "gateway" },
                model: { value: "claude-opus-5-5", source: "gateway" },
                effort: { value: "medium", source: "gateway" },
            },
            reviewer: {
                provider: { value: "claude", source: "gateway" },
                model: { value: "claude-opus-5-5", source: "gateway" },
                effort: { value: "high", source: "gateway" },
            },
        },
        tokens: null,
        line_diff: null,
        duration_ms: null,
        questions: 0,
        escalations: 0,
        work: null,
        work_review: null,
        subtasks: [
            {
                id: 1,
                parent_id: id,
                type: "implementation",
                completion_summary: null,
                check: null,
                assistance_requested: false,
                assistance_kind: null,
                assistance_question: null,
                assistance_reason: null,
                fixup_problem: null,
                position: 1,
                title: "First step",
                brief: "Acceptance details",
                deliverables: [],
                status: "todo",
                implementer_agent_thread_id: null,
                tokens: null,
                line_diff: null,
                duration_ms: null,
                questions: 0,
                escalations: 0,
            },
        ],
    };
}

async function openTasks(answer: Transport) {
    return openApp("/tasks", {
        wrapTransport: (inner) => (method, path, body) =>
            path.endsWith("/agents") || path.endsWith("/comments")
                ? Promise.resolve({ status: 200, payload: { data: [] } })
                : path.startsWith("/api/v1/tasks")
                  ? answer(method, path, body)
                  : inner(method, path, body),
    });
}

it("groups every status, opens details, and keeps unsuccessful outcomes visible", async () => {
    const statuses: TaskGroup["status"][] = [
        "todo",
        "backlog",
        "reserved",
        "running",
        "reviewing",
        "settling",
        "completed",
        "failed",
        "cancelled",
    ];
    const groups = statuses.map((status, index) => group(index + 1, status));
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? groups : groups[0] },
    }));
    await expect
        .element(pane("Todo").getByRole("link", { name: "Open task: Feature 1", exact: true }))
        .toBeVisible();
    expect(screenText()).toContain("Tasks │ 9");
    expect(pane("Backlog").getByRole("link").all()).toHaveLength(1);
    await expect.element(pane("Backlog")).toMatchTextContent("EXA-2");
    await expect.element(pane("Backlog")).not.toMatchTextContent("Being prepared");
    expect(document.querySelector(".navigation-page-header")?.textContent?.trim()).toBe("Tasks");
    expect(pane("In progress").getByRole("link").all()).toHaveLength(4);
    expect(pane("Done").getByRole("link").all()).toHaveLength(3);
    await expect.element(pane("In progress")).toMatchTextContent("0/1");
    await expect.element(pane("In progress")).not.toMatchTextContent("Running");
    await expect.element(pane("Done")).toMatchTextContent("Failed");
    await expect.element(pane("Done")).toMatchTextContent("Cancelled");
    await expect.element(pane("Todo")).toMatchTextContent("EXA-1");
    await pane("Todo").getByRole("link").click();
    await expect.element(pane("Description")).toMatchTextContent("Deliver the requested feature.");
    await expect.element(pane("Task")).toMatchTextContent("Todo");
    await expect.element(pane("Subtasks")).toMatchTextContent("First step");
    await expect.element(pane("Subtasks")).not.toMatchTextContent("Acceptance details");
    expect(app.url()).toBe("/tasks/1");
    app.router.history.back();
    await expect.element(pane("Todo")).toBeVisible();
});

it("opens a task without changing its review status", async () => {
    const task = group(1, "waiting_for_review");
    await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await pane("In progress").getByRole("link").click();
    await expect.element(pane("Description")).toMatchTextContent("Deliver the requested feature.");
    await expect.element(pane("Task")).toMatchTextContent("In progress");
    expect(queryClient.getQueryData<TaskGroup>(["tasks", "1"])?.status).toBe("waiting_for_review");
});

it("distinguishes direction requests from failures on task and subtask cards", async () => {
    const direction = {
        ...group(1, "running"),
        assistance_requested: true,
        assistance_kind: "direction" as const,
        assistance_question: "Should discount codes combine with sale prices?",
    };
    const failure = {
        ...group(2, "reviewing"),
        assistance_requested: true,
        assistance_kind: "failure" as const,
        assistance_reason: "The check failed.",
    };
    const resolved = {
        ...direction,
        id: 3,
        title: "Resolved request",
        assistance_requested: false,
    };
    direction.subtasks = [
        { ...direction.subtasks[0]!, assistance_requested: true, assistance_kind: "direction" },
        {
            ...direction.subtasks[0]!,
            id: 2,
            title: "Failed check",
            assistance_requested: true,
            assistance_kind: "failure",
        },
    ];
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: {
            data: path === "/api/v1/tasks?limit=100" ? [direction, failure, resolved] : direction,
        },
    }));
    const card = (title: string) =>
        page.getByRole("link", { name: `Open task: ${title}`, exact: true });
    await expect.element(card(direction.title)).toMatchTextContent("Needs your direction");
    await expect.element(card(direction.title)).not.toMatchTextContent("Needs attention");
    await expect.element(card(failure.title)).toMatchTextContent("Needs attention");
    await expect.element(card(failure.title)).not.toMatchTextContent("Needs your direction");
    await expect.element(card(resolved.title)).not.toMatchTextContent("Needs your direction");
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
    await expect
        .element(pane("Todo").getByRole("link", { name: "Open subtask: First step" }))
        .toMatchTextContent("Needs your direction");
    await expect
        .element(pane("Todo").getByRole("link", { name: "Open subtask: Failed check" }))
        .toMatchTextContent("Needs attention");
});

it("leads a direction request with its question and shows question and escalation counts", async () => {
    const task = {
        ...group(1, "running"),
        assistance_requested: true,
        assistance_kind: "direction" as const,
        assistance_question: "Should discount codes combine with sale prices?",
        questions: 4,
        escalations: 2,
    };
    task.subtasks[0] = { ...task.subtasks[0]!, questions: 3, escalations: 1 };
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
    await expect.element(pane("Needs your direction")).toMatchTextContent(task.assistance_question);
    const content = document.querySelector('[aria-label="Needs your direction"]')!.parentElement!;
    const frames = [...content.querySelectorAll("section.frame")];
    expect(frames[0]?.getAttribute("aria-label")).toBe("Needs your direction");
    expect(frames.indexOf(document.querySelector('[aria-label="Task"]')!)).toBeGreaterThan(0);
    expect(frames.indexOf(document.querySelector('[aria-label="Description"]')!)).toBeGreaterThan(
        0,
    );
    await expect.element(pane("Task").getByTitle("4", { exact: true })).toBeVisible();
    await expect.element(pane("Task")).toMatchTextContent(/Questions\s*4/);
    await expect.element(pane("Task")).toMatchTextContent(/Escalations\s*2/);
    // Visibility assertions alone do not detect rows clipped by a scrolling frame body.
    const properties = document.querySelector('[aria-label="Task"] .frame-body')!;
    expect(properties.scrollHeight).toBeLessThanOrEqual(properties.clientHeight);
    const bodyBounds = properties.getBoundingClientRect();
    for (const row of properties.querySelectorAll(".row")) {
        const bounds = row.getBoundingClientRect();
        expect(bounds.top).toBeGreaterThanOrEqual(bodyBounds.top);
        expect(bounds.bottom).toBeLessThanOrEqual(bodyBounds.bottom);
    }
    await pane("Todo").getByRole("link").click();
    await expect.element(pane("Task")).toMatchTextContent(/Questions\s*3/);
    await expect.element(pane("Task")).toMatchTextContent(/Escalations\s*1/);
    expect(document.querySelector('[aria-label="Needs your direction"]')).toBeNull();
});

it.each(["failure", "direction"] as const)(
    "does not lead with a stale question for %s without an open direction request",
    async (kind) => {
        const task = {
            ...group(1, "running"),
            assistance_requested: kind === "failure",
            assistance_kind: kind,
            assistance_question: "This old question must not lead the page.",
        };
        const app = await openTasks(async (_, path) => ({
            status: 200,
            payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
        }));
        await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
        await expect.element(pane("Task")).toBeVisible();
        expect(document.querySelector('[aria-label="Needs your direction"]')).toBeNull();
        expect(document.body.textContent).not.toContain(task.assistance_question);
        await expect.element(pane("Task")).toMatchTextContent(/Questions\s*0/);
        await expect.element(pane("Task")).toMatchTextContent(/Escalations\s*0/);
    },
);

it("shows an empty task board without lanes only after a successful response", async () => {
    await openTasks(async () => ({ status: 200, payload: { data: [] } }));
    await expect.element(page.getByText("No tasks yet.", { exact: true })).toBeVisible();
    expect(screenText()).toContain("Tasks │ 0");
    expect(document.querySelector(".kanban-board")).toBeNull();
    for (const column of ["Backlog", "Todo", "In progress", "Done"]) {
        expect(document.querySelector(`[aria-label="${column}"]`)).toBeNull();
    }
});

function expectFilledLanes(board: Element, titles: string[]): void {
    const lanes = [...board.querySelectorAll<HTMLElement>(":scope > .frame")];
    expect(lanes.map((lane) => lane.getAttribute("aria-label"))).toEqual(titles);
    const widths = lanes.map((lane) => lane.getBoundingClientRect().width);
    for (const width of widths) {
        expect(Math.abs(width - widths[0]!)).toBeLessThan(1.5);
    }
    const tracks = getComputedStyle(board).gridTemplateColumns.split(" ");
    expect(tracks).toHaveLength(window.innerWidth >= 1024 ? titles.length : 1);
}

it("hides empty task lanes and shares the width as cards move between statuses", async () => {
    let groups = [group(1, "backlog"), group(2, "failed")];
    await openTasks(async () => ({ status: 200, payload: { data: groups } }));
    await expect.element(pane("Backlog")).toMatchTextContent("Feature 1");
    expectFilledLanes(document.querySelector(".kanban-board")!, ["Backlog", "Done"]);
    expect(document.querySelector('[aria-label="Todo"]')).toBeNull();
    expect(document.querySelector('[aria-label="In progress"]')).toBeNull();
    try {
        await page.viewport(390, 844);
        expectFilledLanes(document.querySelector(".kanban-board")!, ["Backlog", "Done"]);
    } finally {
        await page.viewport(1280, 800);
    }
    groups = [group(1, "todo")];
    await queryClient.invalidateQueries();
    await expect.element(pane("Todo")).toMatchTextContent("Feature 1");
    expectFilledLanes(document.querySelector(".kanban-board")!, ["Todo"]);
    groups = [];
    await queryClient.invalidateQueries();
    await expect.element(page.getByText("No tasks yet.", { exact: true })).toBeVisible();
    expect(document.querySelector(".kanban-board")).toBeNull();
});

it("hides empty subtask lanes, shares their width, and shows no subtask list for a draft without one", async () => {
    let task = group(1, "running");
    task.subtasks = [
        { ...task.subtasks[0]!, status: "running" },
        { ...task.subtasks[0]!, id: 2, position: 2, title: "Second step", status: "completed" },
    ];
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
    await expect.element(pane("In progress")).toMatchTextContent("First step");
    expectFilledLanes(document.querySelector('[aria-label="Subtasks"] .kanban-board')!, [
        "In progress",
        "Done",
    ]);
    expect(document.querySelector('[aria-label="Todo"]')).toBeNull();
    task = { ...task, subtasks: [task.subtasks[1]!] };
    await queryClient.invalidateQueries();
    await expect.element(pane("In progress")).not.toBeInTheDocument();
    await expect.element(pane("Done")).toMatchTextContent("Second step");
    expectFilledLanes(document.querySelector('[aria-label="Subtasks"] .kanban-board')!, ["Done"]);
    task = { ...task, subtasks: [] };
    await queryClient.invalidateQueries();
    // A draft with no subtask and no work yet shows no empty subtask list.
    await expect.element(page.getByRole("region", { name: "Subtasks" })).not.toBeInTheDocument();
    expect(document.querySelector('[aria-label="Deliverables"]')).toBeNull();
});

it("explains a disabled extension and can retry a failed request", async () => {
    let disabled = true;
    await openTasks(async () =>
        disabled
            ? {
                  status: 409,
                  payload: { error: { code: "extension.disabled", message: "Disabled" } },
              }
            : { status: 200, payload: { data: [group(1, "todo")] } },
    );
    await expect.element(page.getByRole("alert")).toMatchTextContent("Tasks are disabled");
    expect(document.querySelector('[aria-label="Todo"]')).toBeNull();
    disabled = false;
    await page.getByRole("button", { name: "Try again" }).click();
    await expect.element(pane("Todo")).toMatchTextContent("Feature 1");
});

it("shows missing task errors on a direct detail URL", async () => {
    const app = await openTasks(async () => ({
        status: 404,
        payload: { error: { code: "not_found", message: "Task not found" } },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "999" } });
    await expect.element(page.getByRole("alert")).toMatchTextContent("Task not found");
});

it("shows completed subtask counts on in-progress cards instead of a running label", async () => {
    const task = group(1, "running");
    const statusAt = (id: number, status: TaskGroup["subtasks"][number]["status"]) => ({
        ...task.subtasks[0]!,
        id,
        position: id,
        title: `Step ${id}`,
        status,
    });
    task.subtasks = [
        statusAt(1, "completed"),
        statusAt(2, "completed"),
        statusAt(3, "running"),
        statusAt(4, "todo"),
        statusAt(5, "failed"),
    ];
    await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await expect.element(pane("In progress")).toMatchTextContent("2/5");
    await expect.element(pane("In progress")).not.toMatchTextContent("Running");
    await expect
        .element(pane("In progress").getByLabelText("2 of 5 subtasks completed"))
        .toBeVisible();
});

it("lets the keyboard activate a focused card", async () => {
    await openTasks(async (_, path) => ({
        status: 200,
        payload: {
            data: path === "/api/v1/tasks?limit=100" ? [group(1, "running")] : group(1, "running"),
        },
    }));
    await expect.element(pane("In progress").getByRole("link")).toBeVisible();
    (document.querySelector('a[href="/tasks/1"]') as HTMLAnchorElement).focus();
    await userEvent.keyboard("{Enter}");
    await expect.element(pane("Task")).toMatchTextContent("In progress");
});

it("groups subtasks by status and keeps their sequence within columns", async () => {
    const task = group(1, "running");
    const statuses = [
        "completed",
        "todo",
        "reviewing",
        "running",
        "reserved",
        "failed",
        "cancelled",
        "todo",
    ] as const;
    task.subtasks = statuses
        .map((status, index) => ({
            ...task.subtasks[0]!,
            id: index + 1,
            position: index + 1,
            title: `Step ${index + 1}`,
            status,
        }))
        .reverse();
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
    await expect.element(pane("Todo")).toMatchTextContent("Step 2");
    const titles = (column: string) =>
        [...document.querySelectorAll(`[aria-label="${column}"] a h2`)].map(
            (element) => element.textContent,
        );
    expect(titles("Todo")).toEqual(["Step 2", "Step 8"]);
    expect(titles("In progress")).toEqual(["Step 3", "Step 4", "Step 5"]);
    expect(titles("Done")).toEqual(["Step 1", "Step 6", "Step 7"]);
    await expect.element(pane("Todo")).toMatchTextContent("EXA-2");
    await expect.element(pane("Todo")).not.toMatchTextContent("Acceptance details");
    await expect.element(pane("Done")).toMatchTextContent("Failed");
    await expect.element(pane("Done")).toMatchTextContent("Cancelled");
});

it("shows card identity, separate line changes and elapsed time, with tokens in details", async () => {
    const task = group(1, "running");
    task.tokens = 1500;
    task.line_diff = 13_998;
    task.lines_added = 23_320;
    task.lines_deleted = 9_322;
    task.duration_ms = 5000;
    task.subtasks = [
        {
            ...task.subtasks[0]!,
            tokens: 1200,
            line_diff: 5,
            duration_ms: 4000,
        },
    ];
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await expect.element(pane("In progress")).toMatchTextContent("EXA-1");
    await expect.element(pane("In progress")).toMatchTextContent("+23.32K");
    await expect.element(pane("In progress")).toMatchTextContent("−9.322K");
    await expect.element(pane("In progress")).toMatchTextContent("1.5K");
    await expect.element(pane("In progress")).toMatchTextContent("0/1");
    await expect.element(pane("In progress")).toMatchTextContent("<1m");
    await expect.element(pane("In progress")).not.toMatchTextContent("Running");
    await expect.element(pane("In progress")).not.toMatchTextContent("tokens");
    await pane("In progress").getByRole("link").click();
    await expect.element(pane("Task")).toMatchTextContent("Tokens");
    await expect.element(pane("Task")).toMatchTextContent("1.5K");
    await expect.element(pane("Task").getByTitle("1,500")).toBeVisible();
    await expect.element(pane("Task")).toMatchTextContent("Line diff");
    await expect.element(pane("Task")).toMatchTextContent("+23.32K −9.322K");
    await expect.element(pane("Task").getByTitle("+23,320 −9,322")).toBeVisible();
    await expect.element(pane("Task")).toMatchTextContent("5s");
    await expect.element(pane("Todo")).toMatchTextContent("First step");
    await expect.element(pane("Todo")).toMatchTextContent("1.2K");
    await expect.element(pane("Todo")).not.toMatchTextContent("tokens");
    await pane("Todo").getByRole("link", { name: "Open subtask: First step" }).click();
    await expect.element(pane("Task")).toMatchTextContent("First step");
    await expect.element(pane("Task")).toMatchTextContent("1.2K");
    await expect.element(pane("Task")).toMatchTextContent("5");
    await expect.element(pane("Task")).not.toMatchTextContent("1.5K");
    expect(app.url()).toBe("/tasks/1/subtasks/1");
});

it("opens a subtask with its own detail and returns to the parent board", async () => {
    const task = group(1, "running");
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });
    await pane("Todo").getByRole("link", { name: "Open subtask: First step" }).click();
    await expect.element(pane("Task")).toMatchTextContent("First step");
    await expect.element(pane("Task")).toMatchTextContent("Todo");
    await expect.element(pane("Task")).toMatchTextContent("example-project");
    await expect.element(pane("Description")).toMatchTextContent("Acceptance details");
    expect(document.querySelector('[aria-label="Subtasks"]')).toBeNull();
    expect(app.url()).toBe("/tasks/1/subtasks/1");
    await page
        .getByRole("navigation", { name: "Breadcrumb" })
        .getByText("Feature 1", { exact: true })
        .click();
    await expect.element(pane("Subtasks")).toBeVisible();
    expect(app.url()).toBe("/tasks/1");
});

it("shows a task with no subtask with its deliverables, check, agents and review state", async () => {
    const base = group(1, "reviewing");
    const work = {
        ...base.subtasks[0]!,
        id: 7,
        type: "work" as const,
        title: base.title,
        brief: base.brief,
        status: "reviewing" as const,
        implementer_agent_thread_id: 70,
        deliverables: [
            {
                id: "tests",
                type: "command",
                description: "The feature tests pass",
                command: "vendor/bin/pest",
                directory: ".",
            },
            {
                id: "regression",
                type: "command",
                description: "The regression test fails before the fix",
                command: "vendor/bin/pest tests/Feature/ExportTest.php",
                directory: ".",
                fails_on_base: true,
                paths: ["tests/Feature/ExportTest.php"],
            },
        ] as unknown as (typeof base.subtasks)[0]["deliverables"],
        check: {
            id: 3,
            kind: "handoff" as const,
            status: "passed" as const,
            started_at: "2026-09-23T09:41:05+00:00",
            finished_at: "2026-09-23T09:42:17+00:00",
            exit_code: 0,
            changed_paths: [],
            failed_step: null,
            output: "Tests: 4 passed",
        },
    };
    // The work stays running while the reviewer reviews: the Review row reads work_review, not the work's status.
    const task: TaskGroup = {
        ...base,
        subtasks: [],
        work: { ...work, status: "running" },
        work_review: "reviewing",
    };
    const comments: string[] = [];
    const app = await openApp("/tasks", {
        wrapTransport: (inner) => (method, path, body) => {
            if (path.endsWith("/comments")) comments.push(path);
            return path.endsWith("/agents")
                ? Promise.resolve({
                      status: 200,
                      payload: {
                          data: [
                              {
                                  id: 70,
                                  task_group_id: 1,
                                  task_id: 7,
                                  role: "implementer",
                                  model: "claude-opus-5-5",
                                  state: "done",
                              },
                              {
                                  id: 71,
                                  task_group_id: 1,
                                  task_id: 7,
                                  role: "reviewer",
                                  model: "claude-opus-5-5",
                                  state: "working",
                              },
                          ],
                      },
                  })
                : path.endsWith("/comments")
                  ? Promise.resolve({ status: 200, payload: { data: [] } })
                  : path.startsWith("/api/v1/tasks")
                    ? Promise.resolve({
                          status: 200,
                          payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
                      })
                    : inner(method, path, body);
        },
    });
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });

    await expect.element(pane("Deliverables")).toMatchTextContent("The feature tests pass");
    await expect.element(pane("Deliverables")).toMatchTextContent("vendor/bin/pest in .");
    await expect.element(pane("Task")).toMatchTextContent("WorkRunning");
    await expect.element(pane("Task")).toMatchTextContent("ReviewIn review");
    await expect
        .element(pane("Deliverables").getByRole("article", { name: "tests" }))
        .not.toMatchTextContent("Must fail on the start commit");
    await expect
        .element(pane("Deliverables").getByRole("article", { name: "regression" }))
        .toMatchTextContent(
            "Must fail on the start commit and pass on the working tree; paths tests/Feature/ExportTest.php; vendor/bin/pest tests/Feature/ExportTest.php in .",
        );
    await expect.element(pane("Comments")).toMatchTextContent("Passed");
    await expect.element(pane("Agents")).toMatchTextContent("Reviewer");
    await expect.element(pane("Agents")).toMatchTextContent("Implementer");
    await expect.element(pane("Agents")).toMatchTextContent("EXA-1");
    await expect.element(pane("Agents")).not.toMatchTextContent("EXA-7");
    expect(document.querySelector('[aria-label="Subtasks"]')).toBeNull();
    expect(comments).toContain("/api/v1/tasks/1/comments");
});

it("links the group's pull request in the task properties", async () => {
    const task = {
        ...group(1, "settling"),
        pr_url: "https://github.com/hardimpactdev/orbit/pull/612",
    };
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });

    const link = pane("Task").getByRole("link", { name: "hardimpactdev/orbit#612" });
    await expect.element(link).toBeVisible();
    await expect
        .element(link)
        .toHaveAttribute("href", "https://github.com/hardimpactdev/orbit/pull/612");
});

it("loads a subtask URL directly and refuses an unknown subtask", async () => {
    const task = group(1, "running");
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [task] : task },
    }));
    await app.router.navigate({
        to: "/tasks/$id/subtasks/$subtaskId",
        params: { id: "1", subtaskId: "1" },
    });
    await expect.element(pane("Description")).toMatchTextContent("Acceptance details");
    expect(document.querySelector('[aria-label="Subtasks"]')).toBeNull();
    await app.router.navigate({
        to: "/tasks/$id/subtasks/$subtaskId",
        params: { id: "1", subtaskId: "999" },
    });
    await expect.element(page.getByRole("alert")).toMatchTextContent("Subtask not found");
    expect(document.querySelector('[aria-label="Description"]')).toBeNull();
});

it("shows Instance overview and an Instance-scoped Tasks board with keyboard tabs", async () => {
    const owned = {
        ...group(80, "running"),
        title: "Fix this Instance",
        taskable_type: "instance",
        taskable_id: 1,
    };
    const other = {
        ...group(81, "todo"),
        title: "Another Instance task",
        taskable_type: "instance",
        taskable_id: 2,
    };
    const unassigned = { ...group(82, "todo"), title: "Unassigned task" };
    await openApp("/instances/1", {
        wrapTransport: (inner) => (method, path, body) =>
            path === "/api/v1/tasks?limit=100"
                ? Promise.resolve({ status: 200, payload: { data: [owned, other, unassigned] } })
                : inner(method, path, body),
    });
    await expect
        .element(page.getByRole("tab", { name: "Overview", exact: true }))
        .toHaveAttribute("aria-selected", "true");
    await expect.element(pane("Application log")).toBeVisible();
    await expect.element(page.getByRole("tab", { name: /^Tasks/ })).toMatchTextContent(/Tasks\s*1/);
    await page.getByRole("tab", { name: /^Tasks/ }).click();
    await expect
        .element(page.getByRole("link", { name: "Open task: Fix this Instance" }))
        .toBeVisible();
    await expect
        .element(page.getByRole("link", { name: "Open task: Another Instance task" }))
        .not.toBeInTheDocument();
    await expect
        .element(page.getByRole("link", { name: "Open task: Unassigned task" }))
        .not.toBeInTheDocument();
    await expect.element(pane("Application log")).not.toBeInTheDocument();
    await userEvent.keyboard("{ArrowUp}");
    await expect
        .element(page.getByTestId("instance-dependencies"))
        .toHaveAttribute("aria-selected", "true");
    await userEvent.keyboard("{ArrowUp}");
    await expect
        .element(page.getByRole("tab", { name: "Overview", exact: true }))
        .toHaveAttribute("aria-selected", "true");
    await expect.element(pane("Application log")).toBeVisible();
    queryClient.setQueryData(["tasks"], [other, unassigned]);
    await expect
        .element(page.getByRole("tab", { name: "Tasks", exact: true }))
        .toMatchTextContent("Tasks");
    queryClient.setQueryData(["tasks"], [owned, other, unassigned]);
    await expect.element(page.getByRole("tab", { name: /^Tasks/ })).toMatchTextContent(/Tasks\s*1/);
});

it("hides the Instance Tasks tab and skips task queries when the extension starts disabled", async () => {
    const app = await openApp("/instances/1", { tasks: false });
    await expect
        .poll(() => queryClient.getQueryData(["extensions"]))
        .toEqual({
            tasks: false,
            "ai-router": false,
            documents: true,
            vault: false,
            conn: false,
        });

    await expect
        .element(page.getByRole("tab", { name: "Overview", exact: true }))
        .toHaveAttribute("aria-selected", "true");
    await expect.element(page.getByRole("tab", { name: /^Tasks/ })).not.toBeInTheDocument();
    expect(queryClient.getQueryData(["tasks"])).toBeUndefined();
    expect(app.gateway.requests.some((request) => request.path === "/api/v1/tasks?limit=100")).toBe(
        false,
    );
});

it("returns an Instance to Overview when tasks are disabled with task data cached", async () => {
    const owned = {
        ...group(90, "running"),
        title: "Cached Instance task",
        taskable_type: "instance",
        taskable_id: 1,
    };
    let taskRequests = 0;
    const app = await openApp("/instances/1", {
        wrapTransport: (inner) => (method, path, body) => {
            if (path === "/api/v1/tasks?limit=100") {
                taskRequests++;

                return Promise.resolve({ status: 200, payload: { data: [owned] } });
            }

            return inner(method, path, body);
        },
    });

    await expect.poll(() => queryClient.getQueryData(["tasks"])).toEqual([owned]);
    await page.getByRole("tab", { name: /^Tasks/ }).click();
    await expect
        .element(page.getByRole("link", { name: "Open task: Cached Instance task" }))
        .toBeVisible();

    app.gateway.disableTasks();
    await queryClient.invalidateQueries({ queryKey: ["extensions"] });
    await expect
        .poll(() => queryClient.getQueryData(["extensions"]))
        .toEqual({
            tasks: false,
            "ai-router": false,
            documents: true,
            vault: false,
            conn: false,
        });

    await expect.element(page.getByRole("tab", { name: /^Tasks/ })).not.toBeInTheDocument();
    await expect
        .element(page.getByRole("tab", { name: "Overview", exact: true }))
        .toHaveAttribute("aria-selected", "true");
    await expect.element(pane("Application log")).toBeVisible();
    expect(queryClient.getQueryData(["tasks"])).toEqual([owned]);
    expect(document.body.textContent).not.toContain("Cached Instance task");
    expect(taskRequests).toBe(1);
});

it("does not load cached Tasks data on a direct route when the extension is disabled", async () => {
    const app = await openApp("/tasks", { tasks: false });
    await expect
        .poll(() => queryClient.getQueryData(["extensions"]))
        .toEqual({
            tasks: false,
            "ai-router": false,
            documents: true,
            vault: false,
            conn: false,
        });

    await expect
        .element(page.getByText("The tasks extension is disabled on this Gateway."))
        .toBeVisible();
    expect(queryClient.getQueryData(["tasks"])).toBeUndefined();
    expect(app.gateway.requests.some((request) => request.path === "/api/v1/tasks?limit=100")).toBe(
        false,
    );
});

it("shows resolved implementer and reviewer agent settings on a task group and updates them on refetch", async () => {
    let current = group(1, "running");
    const app = await openTasks(async (_, path) => ({
        status: 200,
        payload: { data: path === "/api/v1/tasks?limit=100" ? [current] : current },
    }));
    await app.router.navigate({ to: "/tasks/$id", params: { id: "1" } });

    await expect
        .element(pane("Task"))
        .toMatchTextContent(/Implementer\s*claude \/ claude-opus-5-5 \/ medium \(gateway\)/);
    await expect
        .element(pane("Task"))
        .toMatchTextContent(/Reviewer\s*claude \/ claude-opus-5-5 \/ high \(gateway\)/);

    current = {
        ...current,
        implementer_provider: "claude",
        implementer_model: "claude-opus-5-5",
        implementer_effort: "high",
        reviewer_provider: "codex",
        reviewer_model: "gpt-6.1-sol",
        reviewer_effort: "high",
        resolved_agents: {
            implementer: {
                provider: { value: "claude", source: "group" },
                model: { value: "claude-opus-5-5", source: "group" },
                effort: { value: "high", source: "group" },
            },
            reviewer: {
                provider: { value: "codex", source: "group" },
                model: { value: "gpt-6.1-sol", source: "group" },
                effort: { value: "high", source: "group" },
            },
        },
    };
    await queryClient.invalidateQueries({ queryKey: ["tasks", "1"] });

    await expect
        .element(pane("Task"))
        .toMatchTextContent(/Implementer\s*claude \/ claude-opus-5-5 \/ high \(group\)/);
    await expect
        .element(pane("Task"))
        .toMatchTextContent(/Reviewer\s*codex \/ gpt-6\.1-sol \/ high \(group\)/);
});
