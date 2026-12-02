<?php

declare(strict_types=1);

namespace App\Http\Mcp;

use Laravel\Mcp\Server;

/**
 * The Gateway's Model Context Protocol server: every API operation listed as its own tool.
 *
 * It is the agent-facing alternative to the CLI. The caller is identified the way the API identifies it,
 * by the WireGuard address the request arrives from.
 */
class OrbitServer extends Server
{
    #[\Override]
    protected string $name = 'Orbit Gateway';

    #[\Override]
    protected string $version = '1.0.0';

    /** One page holds the whole catalogue, so a client lists every tool in one request. */
    #[\Override]
    public int $maxPaginationLength = 500;

    #[\Override]
    public int $defaultPaginationLength = 500;

    #[\Override]
    protected string $instructions = <<<'MARKDOWN'
        Operate an Orbit fleet through the Gateway. Every tool is one Gateway API operation and returns the API's JSON, usually `{"data": ..., "meta": {"request_id": ...}}`.

        - You act as the Node whose WireGuard address your connection comes from. A `403` with `peer.identity_unknown` means that address is not an active Node; `node_access.required` means your Node has no access edge to the serving Node.
        - Tool names follow `<family>-<verb>`, for example `node-list`, `instance-show`, `process-restart`. List or show a record before changing it, and pass numeric ids unless the schema says otherwise.
        - A failed call returns the API error envelope `{"status", "error": {"code", "message", "details"}}`. Use `error.code` to decide what to do next; validation failures list the offending fields in `details`.
        - Each tool that starts an operation returns at once with `{"operation": {...}, "poll": {"tool": "operation-show", "after_seconds": 2}}`. Follow its parent record with `operation-show` and the numeric `operation` ID. Wait `poll.after_seconds`, then the `poll_after_seconds` of each reply (null once the Operation has ended), between reads until `status` is `succeeded`, `failed`, or `cancelled`, then read `result` and `error_code`. Operation replies carry the current parent record, never step deltas. After a lost context, `operation-list` finds unfinished operations; `operation-cancel` asks one to stop.
        - Destructive tools are annotated as such. Confirm with the user before removing Nodes, Instances, databases, or Routes.
        - Tasks: prefer small, complete standalone tasks (one PR, own `deliverables`, no subtasks) over splitting; never leave a task with 1 subtask (use 0 or 2+ subtasks, each with a `**Slice:**` section). Creating or editing in `backlog` is unrestricted and returns inline `todo_readiness`. Moving to `todo` requires `**Problem:**`, `**Expected outcome:**`, and `**Guardrails:**` (bold or Markdown headings, each with bullet or numbered list items, such as `Decided:`, `Must hold:`, `Accepted limits:`, `Out of scope:`), no unresolved `<Owner:` markers, and at least one `command` deliverable on the task (or on every subtask) unless the group brief includes a `**Proof:**` section with list items explaining manual verification.
        MARKDOWN;

    #[\Override]
    protected function boot(): void
    {
        $this->methods['tools/call'] = ExtensionAwareCallTool::class;
        $this->tools = $this->catalogue();
    }

    /** @return list<ApiOperationTool> */
    protected function catalogue(): array
    {
        return ToolManifest::default()->tools(app(ApiDispatcher::class));
    }
}
