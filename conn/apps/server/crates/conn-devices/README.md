# conn-devices

iOS Simulators and Android Emulators for agents, on the Macs that Orbit lets their Instance use.
Each operation goes through the Orbit-services door of the Instance's host, which asks the Hub for
permission every time
([Devices for agents](../../../../../docs/concepts/instance-devices.mdx)).

That is the only way Conn Server reaches a device. It opens no SSH connection, installs and starts
no device tools, has no device settings and serves no devices of its own machine. People use
Desktop's Devices panel, which connects to each Mac itself.

| Path | Holds |
| --- | --- |
| `src/service.rs` | `Devices`: what the tools, the command and the end of a thread share |
| `src/macs.rs` | The Macs: the door client, thread sessions, command handles, refusals |
| `src/tool_api.rs` | `device_list`, `device_open`, `device_screenshot`, `device_close` |
| `src/command.rs` | `conn-server device-command`: the command `device_open` returns |
| `src/http.rs` | The plain HTTP client of the door and the command |

The server side: `conn-mcp/src/tools/devices.rs` and `conn-server/src/routes/device_command.rs`
(`/api/device-command`).

## How an agent's device opens

1. `device_list` asks the door for the permitted Macs, and each ready one for its devices. A Mac is
   `node:<name>`. Nothing is kept for the next call.
2. `device_open` opens a session on the Mac and keeps it for the thread, Mac and device. Opening the
   same device again replaces the session.
3. It returns `<conn-server> device-command <server> <id>`. The ID names that session and the agent
   session that opened it, and grants nothing: activity records command lines, and other threads
   can read those. The command turns its arguments into one typed action and posts it to
   `/api/device-command` with the credential in `CONN_DEVICE_CREDENTIAL`.
4. That credential says who calls. Each provider puts its own session's into the environment of the
   agent's shells, only with device tools. It is derived one way from the session's `/mcp` bearer and
   works nowhere else. The server then runs the action only on this machine, for the agent
   session that opened the device, while it is live, has device access and may act.

A session and its command end on `device_close`, on another `device_open` of the device, when the Hub
refuses the Mac, when the thread settles, is archived or is deleted, and when the server ends. The
command also ends with the agent session, also where a shared process (Codex's `app-server`) keeps
the credential for the thread's next one. Permission that comes back revives neither.

A started emulator changes its ID from its name to its serial. `device_open` gives out the session
only once it knows the new ID, and closes it otherwise. A failed or replaced open leaves the
thread's sessions at once. While the Hub gives no answer for its close, it is tried again in the
background, so its place on the host is freed.

An agent, or a build it runs, may print its environment. The engine takes the session's `/mcp`
bearer, its device credential and the Instance credential out of every provider event as it comes in
(`conn-provider/src/event_redactor.rs`). It knows them by value, whatever variable holds them, also
where one is split over output chunks, so no stream, stored row or cold copy has one. Processes of one
user in one Instance can still read each other's environment: this keeps agents apart, not hostile
programs.

Without `ORBIT_SERVICES_URL` and `ORBIT_MODEL_KEY`, and on macOS, agents get no device tools.

## Bounds

JSON answers are capped at 4 MiB and the door's answers, which carry screenshots, at 64 MiB. The
door holds at most 8 agent sessions for an Instance and ends an idle one after 30 minutes; the table
here drops them after the same time.

## What earlier versions left

Earlier versions also served a Device panel from this machine and from Macs over SSH. At start the
server removes the files it wrote into its own state folder to reach devices without asking the Hub:
the launchers in `<state>/device/targets/<session>` and the daemon addresses and tokens in
`<state>/device/hosts/<24 hex digits>.json`. The settings load drops their settings and secrets
([Settings secrets](../../docs/conn-only-areas.md)).

It touches nothing else. With `--state-dir ~/.conn` on a Mac, `device/hosts` also holds the folders
of other servers that used the Mac over SSH, and those stay. So do the npm installs in
`<home>/tools`, `<state>/device/agent-device` and `~/.conn/device`, all unused, and no process is
stopped.
