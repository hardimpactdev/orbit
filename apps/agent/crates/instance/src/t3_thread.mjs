import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const [program, action] = process.argv.slice(1);
const request = JSON.parse(readFileSync(0, "utf8"));
const settled = new Set(["completed", "failed", "cancelled", "interrupted", "rolled_back"]);
const deadline = Date.now() + 42_000;
const budget = () => Math.max(1, deadline - Date.now());
const identifier = (value) => typeof value === "string" && /^[A-Za-z0-9][A-Za-z0-9:._%-]{0,199}$/.test(value);
let session;
let socket;
let result;

async function connect(origin) {
    const response = await fetch(origin + "/api/auth/websocket-ticket", {
        method: "POST",
        headers: { authorization: `Bearer ${session.token}` },
        redirect: "error",
        signal: AbortSignal.timeout(budget()),
    });
    if (!response.ok) throw new Error();
    const ticket = (await response.json()).ticket;
    socket = new WebSocket(origin.replace(/^http:/, "ws:") +
        "/ws?orchestrationProtocol=2&wsTicket=" + encodeURIComponent(ticket));
    const withDeadline = (callback) => {
        let timer;
        return new Promise((resolve, reject) => {
            timer = setTimeout(reject, budget());
            callback(resolve, reject);
        }).finally(() => clearTimeout(timer));
    };
    await withDeadline((resolve, reject) => {
        socket.onopen = resolve;
        socket.onerror = reject;
        socket.onclose = reject;
    });
    let sequence = 0;
    return (tag, payload) => withDeadline((resolve, reject) => {
        const id = String(++sequence);
        socket.onclose = reject;
        socket.onerror = reject;
        socket.onmessage = ({ data }) => {
            try {
                for (const line of String(data).split("\n").filter(Boolean)) {
                    const frame = JSON.parse(line);
                    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
                    if (String(frame.requestId) !== id) continue;
                    if (frame._tag === "Exit") {
                        if (frame.exit._tag === "Success") resolve(frame.exit.value);
                        else reject();
                    } else if (frame._tag === "Chunk") {
                        socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
                        resolve(frame.values?.[0]);
                    }
                }
            } catch {
                reject();
            }
        };
        socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    });
}

function matchingMessage(projection) {
    const messages = projection.messages.filter((message) => message.id === request.message_id);
    if (messages.length === 0) return null;
    if (messages.length !== 1 || messages[0].role !== "user" ||
        messages[0].threadId !== request.thread_id || !identifier(messages[0].runId)) throw new Error();
    return messages[0];
}

function matchingOptions(actual, expected) {
    const entries = (options) => Object.entries(options ?? {}).sort(([a], [b]) => a.localeCompare(b));
    return JSON.stringify(entries(actual)) === JSON.stringify(entries(expected));
}

function matchingSettings(thread) {
    return thread.runtimeMode === request.runtime_mode && thread.interactionMode === "default" &&
        thread.modelSelection?.instanceId === request.provider &&
        thread.modelSelection?.model === request.model &&
        matchingOptions(thread.modelSelection?.options, request.options);
}

async function observe(call) {
    const projection = await call("orchestration.getThreadProjection", { threadId: request.thread_id });
    const thread = projection.thread;
    if (thread?.id !== request.thread_id || thread.archivedAt != null || thread.deletedAt != null ||
        thread.worktreePath != null) throw new Error();
    const message = matchingMessage(projection);
    const run = message === null ? null : projection.runs.find((run) => run.id === message.runId);
    if (message !== null && (run?.userMessageId !== message.id || run.threadId !== thread.id)) throw new Error();
    return { projection, thread, message, run };
}

function questions(projection, run) {
    const pending = projection.runtimeRequests.filter((entry) => entry.status === "pending");
    const result = [];
    if (!pending.length || run === null) return result;
    for (const entry of pending) {
        const owner = projection.nodes.find((node) => node.id === entry.nodeId);
        const item = projection.turnItems.find((item) => item.type === "user_input_request" && item.requestId === entry.id);
        if (entry.kind !== "user_input" || !identifier(entry.id) || owner?.runId !== run.id || !item?.questions?.length) return [];
        for (const asked of item.questions) {
            result.push({
                request_id: entry.id, run_id: run.id, id: String(asked.id ?? ""),
                header: String(asked.header ?? ""), question: String(asked.question ?? ""),
                options: (asked.options ?? []).map((option) => ({
                    label: String(option.label ?? ""), description: String(option.description ?? ""), value: option.value ?? null,
                })),
                multi_select: asked.multiSelect === true, allow_custom_answer: asked.allowCustomAnswer ?? null,
                initial_answer: asked.initialAnswer ?? null, required: asked.required ?? null,
            });
        }
    }
    return Buffer.byteLength(JSON.stringify(result)) <= 12000 && pending.length <= 16 ? result : [];
}

function transcript(projection) {
    const messages = projection.messages.slice(-200);
    const entries = [];
    let bytes = 0;
    for (let index = messages.length - 1; index >= 0; index--) {
        const message = messages[index];
        const entry = {
            id: `${message.runId ?? "run"}:${index}`, kind: "message", label: message.role,
            text: message.role === "assistant" ? message.text : "", at: "",
        };
        bytes += Buffer.byteLength(JSON.stringify(entry));
        if (bytes > 26000) {
            entries.unshift({ id: "orbit-truncated", kind: "message", label: "system",
                text: "[Transcript truncated: older entries omitted from the recorded turn.]", at: "" });
            break;
        }
        entries.unshift(entry);
    }
    return entries;
}

function usage(projection) {
    const turns = projection.providerTurns ?? [];
    if (!turns.length) return null;
    let input = 0, cached = 0, output = 0;
    for (const entry of turns) {
        const turn = entry.turnTokenUsage;
        const reads = turn?.cachedInputTokens ?? 0;
        if (turn?.usageStatus !== "complete" || ![turn.inputTokens, turn.outputTokens, reads].every(
            (value) => Number.isSafeInteger(value) && value >= 0) || reads > turn.inputTokens) return null;
        input += turn.inputTokens - reads;
        cached += reads;
        output += turn.outputTokens;
    }
    return { tokens: input + cached + output, input_tokens: input, cached_input_tokens: cached, output_tokens: output, model_calls: turns.length };
}

function evidence({ projection, thread, message, run }) {
    const pending = projection.runtimeRequests.some((entry) => entry.status === "pending");
    const active = projection.runs.some((entry) => !settled.has(entry.status));
    const capture = action === "read" && request.capture && (settled.has(run?.status) || pending);
    const asked = capture && pending ? questions(projection, run) : [];
    return {
        thread_id: thread.id,
        message_id: message?.id ?? null,
        run_id: run?.id ?? null,
        run_status: run?.status ?? null,
        idle: !pending && !active,
        active,
        pending,
        settings_match: matchingSettings(thread) && (run === null ||
            (run.providerInstanceId === request.provider && run.modelSelection?.model === request.model &&
                matchingOptions(run.modelSelection?.options, request.options))),
        question_ids: [...new Set(asked.map((question) => question.request_id))].sort(),
        usage: capture ? usage(projection) : null,
        private: capture ? { transcript: transcript(projection), questions: asked } : null,
    };
}

async function execute(call) {
    const head = await call("orchestration.subscribeShell", {});
    const projects = (head?.snapshot?.projects ?? []).filter((project) =>
        project.workspaceRoot === request.workspace && project.archivedAt == null);
    if (projects.length !== 1) throw new Error();
    let seen = await observe(call);
    if (seen.thread.projectId !== projects[0].id) throw new Error();

    if (action === "send") {
        if (seen.message !== null && seen.message.text !== request.text) throw new Error();
        if (seen.message === null) {
            const facts = evidence(seen);
            if (!facts.idle || !facts.settings_match) return { ...facts, declined: true };
            await call("orchestration.dispatchCommand", {
                type: "message.dispatch",
                commandId: request.message_id,
                messageId: request.message_id,
                threadId: request.thread_id,
                text: request.text,
                attachments: [],
                dispatchMode: { type: "start_immediately" },
                createdBy: "user",
                creationSource: "server",
            });
            seen = await observe(call);
            if (seen.message?.text !== request.text) throw new Error();
        }
    }

    if (action === "stop") {
        if (seen.run?.id !== request.run_id) throw new Error();
        if (!settled.has(seen.run.status)) {
            if (request.question_ids !== undefined) {
                const expected = [...new Set(questions(seen.projection, seen.run).map((question) => question.request_id))].sort();
                if (JSON.stringify(expected) !== JSON.stringify(request.question_ids)) return { ...evidence(seen), blocked: true };
            }
            await call("orchestration.dispatchCommand", {
                type: "run.interrupt",
                commandId: request.command_id,
                threadId: request.thread_id,
                runId: request.run_id,
                reason: "cancelled",
            });
        }
    }
    while ((action === "read" && request.wait || action === "stop") &&
        seen.run != null && !settled.has(seen.run.status) && Date.now() + 1500 < deadline) {
        if (action === "read" && seen.projection.runtimeRequests.some((entry) => entry.status === "pending")) break;
        await new Promise((resolve) => setTimeout(resolve, 750));
        seen = await observe(call);
    }
    return evidence(seen);
}

try {
    const origin = JSON.parse(readFileSync(process.env.HOME + "/.t3/userdata/server-runtime.json", "utf8")).origin;
    const local = new URL(origin);
    if (local.origin !== origin || local.protocol !== "http:" || !["127.0.0.1", "[::1]"].includes(local.hostname)) throw new Error();
    const scopes = action === "read" ? ["orchestration:read"] : ["orchestration:read", "orchestration:operate"];
    session = JSON.parse(execFileSync(program, [
        "auth", "session", "issue", ...scopes.flatMap((scope) => ["--scope", scope]),
        "--ttl", "1m", "--label", "local thread", "--json",
    ], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 10_000 }));
    result = await execute(await connect(origin));
} catch {
    // RPC and provider diagnostics can quote the submitted text or an authentication credential.
    process.exitCode = 1;
} finally {
    socket?.close();
    if (identifier(session?.sessionId)) {
        try {
            execFileSync(program, ["auth", "session", "revoke", session.sessionId],
                { stdio: "ignore", timeout: 5000 });
        } catch {
            // The one-minute lease expires independently of this process.
        }
    }
}
if (result !== undefined) process.stdout.write(JSON.stringify(result));
