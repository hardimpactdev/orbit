# conn-devices

iOS Simulators and Android Emulators, for two callers that share nothing but the crate:

- **Agents** use the Macs that Orbit lets their Instance use. Each operation goes through the
  Orbit-services door of the Instance's host, which asks the Hub for permission every time
  ([Devices for agents](../../../../../docs/concepts/instance-devices.mdx)).
- **The Device panel** uses its own hosts: this machine, or a Mac over SSH. Agents never reach
  those, and the panel does not show the agents' sessions.

| Path | Holds |
| --- | --- |
| `src/macs.rs` | The agents' Macs: the door client, thread sessions, command handles, refusals |
| `src/tool_api.rs` | `device_list`, `device_open`, `device_screenshot`, `device_close` |
| `src/command.rs` | `conn-server device-command`: the command `device_open` returns |
| `src/service.rs` | `Devices`: the hosts, the published `DeviceServiceState`, `device.*` |
| `src/ssh.rs` | An SSH host: upstream's Node bootstrap, `ssh -L` for the hub and daemon, reconnects |
| `src/local.rs` | This machine: npm installs under `<home>/tools`, the hub and daemon as children |
| `src/hub.rs` | expo-device-hub: list, boot, attach, shutdown, screenshot |
| `src/actions.rs` | Device settings: simctl, serve-sim's helper, adb |
| `src/agent.rs` | The panel hosts' agent-device session names and config files |
| `src/proxy.rs` | The hub proxy's allow-lists and the MJPEG still-frame repeat |
| `src/generated.rs` | From `apps/server`, hand-owned since upstream `05e3674636` |

The server side: `conn-server/src/methods/devices.rs` (the methods) and
`conn-server/src/routes/device_hub.rs` (`/api/device-hub/*`) for the panel;
`conn-mcp/src/tools/devices.rs` and `conn-server/src/routes/device_command.rs`
(`/api/device-command`) for agents.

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

## How a panel device opens

1. `device.list` makes the host ready. For an SSH host: `ssh … sh -c '<PATH setup>
   … exec node'` with T3's bootstrap script on stdin, in mode `probe`, then `start` (or
   `agent-start`). The script installs the pinned expo-device-hub (and agent-device)
   in `~/.conn/device/tools` on the Mac and starts them for this server's owner folder.
2. One `ssh -L` forwards the hub (and the daemon) to loopback ports here. ssh's stdin stays
   open: when the server goes, the remote `cat` ends and the forward with it. Three missed
   health probes in a row, or an ssh exit, reconnect with a backoff of 1 to 30 s.
3. `device.open` boots or attaches through the hub; the Device panel streams through the proxy.

## Bounds

One state behind one lock, published through a watch channel (a slow subscriber skips states).
Command output is capped at 64 MiB; JSON answers at 4 MiB; ssh's stderr tail at 2,000 bytes.
The proxy streams with backpressure (a channel of one chunk); for MJPEG it keeps only the last
frame (at most 16 MiB). The door holds at most 8 agent sessions for an Instance and ends an idle one
after 30 minutes; the table here drops them after the same time.

## Drift

Upstream's bootstrap script, tool pins (`deviceToolVersions.json`), screenshot script and
proxy lists are hand-owned in `src/generated.rs`. Test changes with `cargo test -p conn-devices`.

## Not served

Expo and Simlock hosts (cloud and leased devices): the state leaves `supportsEasHosts` and
`supportsSimlockHosts` out, so clients do not offer them, and `device.easAccount` and
`device.simlockIdentity` answer the upstream device service's own typed error for that case.
