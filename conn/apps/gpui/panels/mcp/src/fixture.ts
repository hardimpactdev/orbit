import type { Change, ConfigRow, Item, ServerConfig, Snapshot } from "@/catalog";
import type { McpHost } from "@/host";
import type { LogEntry, McpServerEntry, McpServerInfo, McpTool } from "@/types";

// Mirrors the desktop design lab's MCP fixture (`tools/design-labs/lab-gpui/src/mock/mcpFixture.ts`)
// so the standalone page can be compared with the lab side by side.

type Mutable<T> = { -readonly [K in keyof T]: T[K] };

const DEMO_URL = "https://orbit.example/mcp";
const DEMO_COMMAND = "orbit mcp serve";
const PROTOCOL = "2025-06-18";
const LANES = ["Backlog", "To do", "In progress", "Done"];

type Pr = { number: number; state: "open" | "closed" | "merged" } | null;
// Same rows as the lab-ios `TASKS` fixture the design lab reads.
const TASK_ROWS: { id: number; title: string; project: string; status: string; pr: Pr }[] = [
  {
    id: 482,
    title: "Image attachments in the composer",
    project: "Conn",
    status: "In progress",
    pr: { number: 1931, state: "open" },
  },
  {
    id: 479,
    title: "Paste performance in long threads",
    project: "Conn",
    status: "In progress",
    pr: { number: 1928, state: "closed" },
  },
  {
    id: 476,
    title: "Fix TLS renewal",
    project: "Orbit",
    status: "In progress",
    pr: { number: 4812, state: "open" },
  },
  {
    id: 471,
    title: "Show the agent's last message above the question so the user has the context to pick the right answer",
    project: "Conn",
    status: "In progress",
    pr: { number: 1924, state: "open" },
  },
  {
    id: 468,
    title: "Retry the deploy step when the node is waking",
    project: "Orbit",
    status: "Done",
    pr: null,
  },
  {
    id: 465,
    title: "Map view",
    project: "Hauzer",
    status: "Done",
    pr: { number: 211, state: "merged" },
  },
  {
    id: 459,
    title: "Sync conflict banner: keep both copies, and explain which device wrote the newer one",
    project: "Vault",
    status: "In progress",
    pr: null,
  },
  {
    id: 474,
    title: "Restore desktop tabs after restart",
    project: "Conn",
    status: "To do",
    pr: null,
  },
  {
    id: 500,
    title: "Drop images from Finder onto a thread",
    project: "Conn",
    status: "Backlog",
    pr: null,
  },
];
const TASKS = TASK_ROWS.map(({ pr: _pr, ...task }) => task);

const taskId = { type: "integer", description: "Orbit task number, for example 476." };

const TOOLS: McpTool[] = [
  {
    name: "search_tasks",
    description: "Search tasks by project and status.",
    inputSchema: {
      type: "object",
      description: "Find tasks in a project and optionally narrow the results by status.",
      properties: {
        project: {
          type: "string",
          description: "Project name. Matching ignores case and surrounding whitespace.",
          examples: ["Conn", "Orbit"],
        },
        statuses: {
          type: "array",
          description: "Match any of these task lanes. Omit to include every lane.",
          items: { type: "string", enum: LANES },
          examples: [["In progress", "To do"]],
        },
        limit: {
          type: "integer",
          description: "Maximum number of tasks to return.",
          minimum: 1,
          maximum: 25,
          default: 10,
          examples: [3],
        },
        include_pr: {
          type: "boolean",
          description:
            "Include the pull request number and state, or null when the task has no pull request.",
          default: false,
          examples: [true],
        },
      },
      required: ["project"],
      examples: [
        { project: "Conn", statuses: ["In progress", "To do"], limit: 3, include_pr: true },
        { project: "Orbit" },
      ],
    },
    annotations: { readOnlyHint: true },
  },
  {
    name: "list_tasks",
    description: "List tasks in the workspace.",
    inputSchema: { type: "object", properties: {} },
    annotations: { readOnlyHint: true },
  },
  {
    name: "get_task",
    description: "Look up a task by number.",
    inputSchema: { type: "object", properties: { id: taskId }, required: ["id"] },
    annotations: { readOnlyHint: true },
  },
  {
    name: "remove_pr_label",
    description: "Remove a label from a GitHub pull request (local simulation).",
    inputSchema: {
      type: "object",
      properties: {
        repository: {
          type: "string",
          description: "GitHub repository in owner/name format.",
          examples: ["nckrtl/conn"],
        },
        number: {
          type: "integer",
          description: "Pull request number.",
          minimum: 1,
          examples: [1931],
        },
        label: {
          type: "string",
          description: "Label to remove. An absent label is already in the requested state.",
          examples: ["needs-review"],
        },
      },
      required: ["repository", "number", "label"],
      examples: [{ repository: "nckrtl/conn", number: 1931, label: "needs-review" }],
    },
    annotations: {
      readOnlyHint: false,
      destructiveHint: true,
      idempotentHint: true,
      openWorldHint: true,
    },
  },
];

const RESOURCES: Item[] = [
  {
    id: "resource:tasks",
    name: "Task index",
    description: "Tasks grouped by project.",
    uri: "orbit://tasks",
    mimeType: "application/json",
  },
  {
    id: "template:task",
    name: "Task record",
    description: "Read one task record.",
    uriTemplate: "orbit://tasks/{id}",
    mimeType: "application/json",
    variables: ["id"],
  },
];

const PROMPTS: Item[] = [
  {
    id: "prompt:review",
    name: "review_task",
    description: "Prepare a review prompt for an Orbit task.",
    arguments: [{ name: "id", required: true, description: taskId.description }],
  },
];

const text = (value: unknown) => ({
  content: [{ type: "text", text: JSON.stringify(value, null, 2) }],
});

function run(name: string, args: Record<string, unknown>): unknown {
  switch (name) {
    case "search_tasks": {
      const project = String(args.project ?? "")
        .trim()
        .toLowerCase();
      const statuses = Array.isArray(args.statuses) ? args.statuses : null;
      const limit = typeof args.limit === "number" ? args.limit : 10;
      return text(
        TASK_ROWS.filter(
          (t) =>
            t.project.toLowerCase() === project && (!statuses || statuses.includes(t.status)),
        )
          .slice(0, limit)
          .map(({ pr, ...t }) => (args.include_pr ? { ...t, pr } : t)),
      );
    }
    case "list_tasks":
      return text(TASKS);
    case "get_task": {
      const task = TASKS.find((t) => t.id === Number(args.id));
      if (!task) return { isError: true, content: [{ type: "text", text: "Task not found." }] };
      return text(task);
    }
    case "remove_pr_label":
      return text({ ...args, present: false });
    default:
      throw new Error(`Unknown tool: ${name}`);
  }
}

const INFO: McpServerInfo = {
  name: "orbit",
  title: "Orbit",
  version: "1.0.0",
  protocolVersion: PROTOCOL,
  capabilities: { tools: true, resources: true, prompts: true, logging: true },
};

const row = (id: string, name: string, hasValue: boolean): ConfigRow => ({
  id,
  name,
  enabled: true,
  hasValue,
});

/** An in-page MCP host for `vite` dev with `?fixture=1`. No network, no credentials. */
export function createFixtureHost(): McpHost {
  let ids = 0;
  let generation = 0;
  let rpc = 0;
  const connected = new Set<string>();
  const logs = new Map<string, LogEntry[]>();
  const configs: Mutable<ServerConfig>[] = [
    {
      id: "orbit",
      name: "Orbit",
      label: "Orbit",
      transport: "http",
      url: DEMO_URL,
      cwd: "",
      headers: [],
      env: [],
      headerNames: [],
      envNames: [],
      selected: true,
      connected: false,
    },
  ];
  const imports = [{ id: "project:orbit", name: "Orbit CLI", transport: "stdio" }];
  const timed = <T>(value: T, extra: { generation?: number } = {}) =>
    Promise.resolve({ value, durationMs: 3, ...extra });

  const entry = (c: Mutable<ServerConfig>): McpServerEntry => ({
    id: c.id,
    label: c.name.trim() || (c.transport === "stdio" ? c.command : c.url) || "New server",
    transport: c.transport,
    url: c.transport === "stdio" ? null : c.url,
    command: c.transport === "stdio" ? c.command : null,
    headerNames: c.headers.map((h) => h.name),
    envNames: c.env.map((e) => e.name),
    selected: c.selected,
    connected: connected.has(c.id),
    ...(connected.has(c.id) && { generation }),
    ...(logs.has(c.id) && { logGeneration: generation }),
  });
  const find = (serverId: string) => {
    const c = configs.find((s) => s.id === serverId);
    if (!c) throw new Error("Unknown server (fixture).");
    return c;
  };
  const snapshot = (): Snapshot => ({
    servers: configs.map((c) => ({ ...c, ...entry(c) })),
    imports: imports.filter((i) => !configs.some((c) => c.id === i.id)),
  });
  const push = (serverId: string, method: string, params: unknown, result: unknown, error = "") => {
    const list = logs.get(serverId) ?? [];
    const id = ++rpc;
    const at = Date.now();
    list.push(
      {
        id: ++ids,
        at,
        kind: "send",
        method,
        rpcId: id,
        isError: false,
        message: { jsonrpc: "2.0", id, method, params },
        text: null,
      },
      {
        id: ++ids,
        at,
        kind: "receive",
        method,
        rpcId: id,
        isError: !!error,
        message: error
          ? { jsonrpc: "2.0", id, error: { code: -32602, message: error } }
          : { jsonrpc: "2.0", id, result },
        text: null,
      },
    );
    logs.set(serverId, list.slice(-200));
  };
  const open = (serverId: string) => {
    const c = find(serverId);
    const address = c.transport === "stdio" ? c.command : c.url;
    if (address !== (c.transport === "stdio" ? DEMO_COMMAND : DEMO_URL))
      throw new Error("Connection refused (fixture).");
    generation += 1;
    connected.add(serverId);
    logs.set(serverId, []);
    push(
      serverId,
      "initialize",
      {
        protocolVersion: PROTOCOL,
        capabilities: {},
        clientInfo: { name: "Conn", version: "fixture" },
      },
      { protocolVersion: PROTOCOL, serverInfo: INFO },
    );
    push(serverId, "tools/list", {}, { tools: TOOLS });
    push(serverId, "resources/list", {}, { resources: RESOURCES.filter((r) => r.uri) });
    push(serverId, "resources/templates/list", {}, {
      resourceTemplates: RESOURCES.filter((r) => r.uriTemplate),
    });
    push(serverId, "prompts/list", {}, { prompts: PROMPTS });
  };
  const ensure = (serverId: string) => {
    if (!connected.has(serverId)) throw new Error("Not connected.");
  };
  const catalog = {
    tools: { status: "ok" as const, count: TOOLS.length },
    resources: { status: "ok" as const, count: RESOURCES.length },
    prompts: { status: "ok" as const, count: PROMPTS.length },
  };
  function configure(change: Change) {
    switch (change.op) {
      case "create":
      case "duplicate":
      case "import": {
        const from = change.op === "duplicate" ? find(change.serverId) : undefined;
        const imported = change.op === "import";
        const next: Mutable<ServerConfig> = {
          ...(from ?? configs[0]),
          id: imported ? change.serverId : "server-" + ++ids,
          name: imported ? "Orbit CLI" : from ? from.name + " copy" : "",
          transport: imported ? "stdio" : (from?.transport ?? "http"),
          url: imported ? null : (from?.url ?? ""),
          command: imported ? DEMO_COMMAND : (from?.command ?? null),
          headers: (from?.headers ?? []).map((h) => ({ ...h, id: "row-" + ++ids })),
          env: (from?.env ?? []).map((e) => ({ ...e, id: "row-" + ++ids })),
          connected: false,
        };
        configs.push(next);
        for (const c of configs) c.selected = c.id === next.id;
        return;
      }
      case "select":
        for (const c of configs) c.selected = c.id === change.serverId;
        return;
      case "delete": {
        const index = configs.findIndex((c) => c.id === change.serverId);
        configs.splice(index, 1);
        connected.delete(change.serverId);
        const neighbor = configs[Math.min(index, configs.length - 1)];
        for (const c of configs) c.selected = c === neighbor;
        return;
      }
      case "edit": {
        const c = find(change.serverId);
        if (change.name !== undefined) c.name = change.name;
        if (change.cwd !== undefined) c.cwd = change.cwd;
        if (change.transport !== undefined) c.transport = change.transport;
        if (change.url !== undefined) c.url = change.url;
        if (change.commandLine !== undefined) c.command = change.commandLine;
        if (change.transport || change.url !== undefined || change.commandLine !== undefined)
          connected.delete(c.id);
        return;
      }
      case "addRow":
        find(change.serverId)[change.kind].push(row("row-" + ++ids, "", false));
        return;
      case "removeRow": {
        const c = find(change.serverId);
        c[change.kind] = c[change.kind].filter((r) => r.id !== change.rowId);
        return;
      }
      case "editRow": {
        const r = find(change.serverId)[change.kind].find((r) => r.id === change.rowId);
        if (!r) throw new Error("Unknown row (fixture).");
        if (change.name !== undefined) r.name = change.name;
        if (change.enabled !== undefined) r.enabled = change.enabled;
        if (change.value !== undefined) r.hasValue = change.value !== "";
      }
    }
  }

  return {
    kind: "fixture",
    servers: () => timed(configs.map(entry)),
    config: (_p, _o, change) => {
      if (change) configure(change);
      return timed(snapshot());
    },
    connect: async (_p, serverId) => {
      open(serverId);
      return timed(
        { serverId, info: INFO, tools: TOOLS, toolsError: null, status: "connected", catalog },
        { generation },
      );
    },
    tools: async (_p, serverId) => {
      ensure(serverId);
      push(serverId, "tools/list", {}, { tools: TOOLS });
      return timed(TOOLS, { generation });
    },
    call: async (_p, serverId, tool, args) => {
      ensure(serverId);
      const result = run(tool, args);
      push(serverId, "tools/call", { name: tool, arguments: args }, result);
      return timed(result, { generation });
    },
    catalog: async (kind, _p, _o, serverId) => {
      ensure(serverId);
      return timed({ items: kind === "resources" ? RESOURCES : PROMPTS }, { generation });
    },
    read: async (action, _p, _o, serverId, _g, id, args) => {
      ensure(serverId);
      const task = TASKS.find((t) => t.id === Number(args.id));
      if (action === "readResource") {
        const item = RESOURCES.find((r) => r.id === id);
        const uri = item?.uri ?? item?.uriTemplate?.replace("{id}", args.id ?? "");
        if (item?.uriTemplate && !task) throw new Error(`Task #${args.id} was not found.`);
        const result = {
          contents: [
            {
              uri,
              mimeType: "application/json",
              text: JSON.stringify(item?.uriTemplate ? task : TASKS, null, 2),
            },
          ],
        };
        push(serverId, "resources/read", { uri }, result);
        return timed(result, { generation });
      }
      if (!task) throw new Error(`Task #${args.id} was not found.`);
      const result = {
        messages: [
          {
            role: "user",
            content: {
              type: "text",
              text: `Review task #${args.id}, “${task.title}”. Summarize its current status and next action.`,
            },
          },
        ],
      };
      push(serverId, "prompts/get", { name: "review_task", arguments: args }, result);
      return timed(result, { generation });
    },
    log: async (action, _p, _o, serverId) => {
      if (action === "clearProtocolLog") logs.set(serverId, []);
      return timed(logs.get(serverId) ?? [], { generation });
    },
    disconnect: async (_p, serverId) => {
      if (connected.delete(serverId)) {
        const list = logs.get(serverId) ?? [];
        list.push({
          id: ++ids,
          at: Date.now(),
          kind: "closed",
          method: null,
          rpcId: null,
          isError: false,
          message: null,
          text: null,
        });
      }
      return timed({ disconnected: true });
    },
    agentConnect: async (_p, input) => {
      const serverId = input.serverId ?? input.server ?? "orbit";
      open(serverId);
      return timed(
        { serverId, info: INFO, catalog, agent: { server: serverId, tools: TOOLS } },
        { generation },
      );
    },
    agentCall: async (_p, input) => {
      const serverId = input.serverId ?? input.server ?? "orbit";
      if (!connected.has(serverId)) open(serverId);
      const args = input.arguments ?? {};
      const result = run(input.tool, args);
      push(serverId, "tools/call", { name: input.tool, arguments: args }, result);
      return timed(
        { serverId, params: { name: input.tool, arguments: args }, result, agent: result },
        { generation },
      );
    },
  };
}
