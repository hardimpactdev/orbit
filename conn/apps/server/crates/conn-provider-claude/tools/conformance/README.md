# Claude recording stub

`stub-claude` stands in for the CLI without calling a model. Copy it into a temporary
directory as an executable. Place the transcript for each start beside it in
`scripts/0.ndjson`, `scripts/1.ndjson` and so on, or use `scripts/default.ndjson`.
Use the recorded CLI transcripts in `../../testdata/cli` or the [constructed case](constructed/README.md).

The stub records arguments, environment, working directory, stdin and shutdown in
`records/<n>.json`. Use a disposable home and synthetic settings. The
`helper_memory` example accepts the path to the copied stub as its first argument.

## Scenarios (`scenarios.json`)

| Scenario                   | Covers                                                          |
| -------------------------- | --------------------------------------------------------------- |
| `fresh_turn`               | first turn: argv, env, `initialize`, prompt                     |
| `resumed_turn`             | a new provider session on the same thread (`--resume`)          |
| `mcp_turn`                 | the `conn` MCP server: allow rule, system prompt, `mcp_set_servers` |
| `permission`               | approval-required: two `can_use_tool` prompts, decline and accept |
| `interrupt`                | `interrupt` during output, the CLI closed, then a second turn in a new CLI (`--resume`): 2 starts |
| `interrupt_twice`          | the same twice: the resumed CLI is interrupted and closed too; 3 starts |
| `model_change_live`        | a model change on a live CLI: `set_model`, `apply_flag_settings` |
| `model_change_restart`     | a model change where the CLI opened in another mode: a new CLI |
| `fork`                     | `forkSession` on disk, then the fork's first turn               |
| `image`                    | an image attachment                                             |
| `settings_bypass_disabled` | settings forbid bypass (downgrade to `auto`), settings entrypoint |
| `live_selection_effort`    | a new effort sent to the running turn: `apply_flag_settings` during the turn |
| `live_selection_model`     | a new model sent to the running turn: nothing until the next turn |
| `stop_background_idle`     | Stop with no turn running while a background task holds the CLI (`interruptTurn` with `requestRuntimeRestart` on the settled turn): the CLI is closed, the next turn resumes in a new one; 2 starts. Its first script is constructed (`constructed/README.md`) |
| `stop_during_boot` | Stop while the stub holds `initialize`, then resume with a second CLI start |
| `stop_during_mcp_registration` | The same while the stub holds `mcp_set_servers`                |
| `read_only_sandbox`        | `approvalPolicy: never` and a read-only sandbox (`policyOverride`), with `conn`: `dontAsk`, the read-only tools and allow rules |
| `instance_binary_home`     | a second instance (`claudeLow`) with a `~` binary path (spaces around it) and a `~` home path with `.` in it |
| `instance_environment`     | an instance environment: plain, sensitive, `CLAUDE_CONFIG_DIR` with `~`, a `~` in another variable (not expanded), `CLAUDE_CODE_ENTRYPOINT` |
| `instance_launch_args`     | `launchArgs`: extra flags (one repeated), `--add-dir` (repeated, variadic), both append flags, `--settings` with a comment and a trailing comma |
| `instance_launch_mode`     | `launchArgs` `--permission-mode acceptEdits --thinking-display omitted` |

The scenarios describe inputs for the stub. An `instance` is a `providerInstances` entry.
Replace `{side}` with the temporary folder name for the stub. Use only synthetic values
because the records include the environment.

Not covered here: steering, subagents, elicitation and dialogs, and a CLI that fails to start.
