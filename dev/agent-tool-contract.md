# The agent Tool: the contract the Hub needs

The agent side is built and proven (`crates/agent/src/executor/agent_install/`). Nick decided on 2026-12-07 that Orbit
has no fleet family (no `fleet:rollout`, `fleet:reboot`, `fleet:conn-server:rollout` or `fleet:peer-dns`). The agent is
a core Tool instead: `orbit-agent`, manager `agent`. Its desired version per node lives in the Hub database. A
rollout converges one node, checks it, then converges the rest; the fast converge fans out.

## Actions

The agent Tool uses the tool actions on main (`docs/concepts/tools.mdx`) with the release Tools' pin. Every action is an
order `{id, kind, params, expires_at}`: a call on `node.<node>.order` over the message bus, answered with its result. The
Hub calls again with the same id until it has the answer. A failure answers `ok: false` with `error` = `"<code>: <detail>"`.

The Tool:

```json
{
  "id": 17,
  "manager": "agent",
  "package": "orbit-agent",
  "desired_version": "2026.12.07-ab12cd3",
  "package_owned": true,
  "release": {
    "url": "https://github.com/hardimpactdev/orbit/releases/download/<tag>/orbit-agent-linux-x86_64.tar.gz",
    "sha256": "<64 lowercase hex: the tarball's SHA-256>",
    "source": "orbit-agent"
  }
}
```

- `desired_version` is required. It names the version folder `/opt/<prefix>-agent/<version>`: 1 to 64 characters of
  `[A-Za-z0-9._+-]`, starting with a letter or digit, not `current`.
- `release.url` is `https` only, without credentials; it reaches curl on standard input. `release.sha256` is the tarball's
  digest, checked before anything is unpacked. `release.source` is the agent binary's path in the tarball. `release.unit`
  must be left out: the agent restarts its own unit.

| Kind | Params | Result |
| --- | --- | --- |
| `tool.install`, `tool.update` | the Tool | `unchanged`: `{package, manager: "agent", status: "installed", outcome: "unchanged", installed_version, desired_version, source_sha256, binary_sha256, unit, acquired: false}`. A swap: `{..., status: "swapping", outcome: "applied", installed_version: <the version that still runs>, install_id, swap_unit, acquired: true}` |
| `tool.converge` | `{tools: [... the Tool ...]}`, beside other Tools | `tools[]` holds the same result with the Tool's `id`, or `{id, status: "failed", error_code, error}`. The agent Tool runs after every other Tool and its result is last. A second agent Tool in one converge fails with `tool.invalid`. |
| `tool.remove` | the Tool | always `tool.core`; nothing runs |

`install` and `update` do the same for the agent Tool: it is always installed.

## What happens on the node

1. The agent checks the pin, checks that it runs from `/opt/<prefix>-agent/<version>/bin/orbit-agent` and that the folder
   is writable (inside a container that mounts its host's agent folder it is read-only: `tool.agent_runtime_read_only`).
2. When `<version>` already runs: `unchanged` if its `.orbit-sha256` marker is the pinned digest. A version without a marker
   (laid down by node bootstrap) is downloaded once; when its binary is the running binary, the markers are
   written and the answer is `unchanged`. Any other digest is `tool.agent_version_conflict`: pin a new version.
3. Otherwise it downloads the tarball, checks the digest, unpacks it and builds the next version folder: the new agent,
   `.orbit-version` and `.orbit-sha256`. It is built under a staging name and renamed last. `current` does not move.
4. It journals the result and answers the call. Only then does it start the swap in the transient unit
   `<prefix>-agent-install.service`, running the previous version's binary (`orbit-agent agent-install-swap <plan>`). The
   swap restarts the agent; an order that comes back after the restart gets the journal's answer, never a second swap.
5. The swap flips `current` with one rename, restarts `<agent unit>`, and waits up to 30 s for the unit's main process to
   run the new binary and record that it is up, then 5 s more in which that process must stay active. On Linux, if the
   managed sibling egress proxy `<prefix>-proxy.service` was already running and needs the new binary, the swap restarts
   it and waits up to 15 s for its main process to run the new binary and accept TCP connections on its `--listen`
   address, then 2 s more of active/listener stability. An inactive, missing, or unrelated proxy service is never
   enabled, started, or restarted.
6. On any failure it flips `current` back, restores the previous agent (and restores `<prefix>-proxy.service` if it was
   restarted), and records `rolled_back` (or `rollback_failed` when the previous version does not come back cleanly).
   Superseded version folders are pruned only after a verified install and before recording `installed`, keeping
   `current`, `previous`, and every version referenced by a running executable (failing closed if the process table is
   unreadable).

## Heartbeat fields

The agent reports them to the Hub with its whole state (`hub.state.<node>`), when it connects and when they change:

| Field | Meaning |
| --- | --- |
| `runtime_version` | The version folder the agent runs from, or `null` outside the agent folder. |
| `sha256` | The running binary's SHA-256. |
| `install` | The last swap: `{id, version, previous, outcome: "swapping" \| "installed" \| "rolled_back" \| "rollback_failed", error, at}`, or `null`. |

Older agents send none of these; the fields default to `null`.

## What the Hub does

- Record `desired_version` and the pin (`url`, `sha256`, `source`) of the agent Tool per node. Refuse removing or turning
  it off with `tool.core`; the agent refuses `tool.remove` too.
- Send the Tool in `tool.install`, `tool.update` or `tool.converge`. On `outcome: unchanged` the node is done. On
  `status: swapping`, keep `install_id` and wait for a heartbeat whose `install.id` is that id and whose outcome is not
  `swapping` (allow up to 120 s: forward agent + managed proxy checks, rollback checks, and a heartbeat interval).
  - `installed` with `runtime_version == desired_version`: done.
  - `rolled_back`: fail the node with `install.error`'s code. The previous version runs.
  - `rollback_failed`, or no such heartbeat in time: fail the node and alert; the node needs a person.
- Drift: compare the heartbeat's `runtime_version` with `desired_version`, and the binary: the `binary_sha256` of the last
  `unchanged` or the heartbeat's `sha256` after an install.
- Rollout: converge one node, check it as above, then converge the rest.

## Error codes

| Code | Meaning |
| --- | --- |
| `tool.core` | The agent Tool cannot be removed or turned off. |
| `tool.package_invalid` | The agent manager writes only `orbit-agent`. |
| `tool.release_invalid` | Missing or bad `desired_version`, `release`, `url`, `sha256` or `source`, or a `unit` set. |
| `tool.release_download_failed` | The agent could not download the tarball. |
| `tool.release_checksum_mismatch` | The tarball is not the pin. Nothing changed. |
| `tool.release_layout_mismatch` | The tarball has no executable `source`. Nothing changed. |
| `tool.agent_not_in_runtime` | The agent does not run from `/opt/<prefix>-agent/<version>/bin/orbit-agent`. |
| `tool.agent_runtime_read_only` | The agent folder is a read-only mount; update the host that owns it. |
| `tool.agent_not_under_systemd` | The agent is not running under its systemd unit. |
| `tool.agent_runtime_drift` | `current` already points at the pinned version, but the agent runs another one. |
| `tool.agent_version_conflict` | The running version has another digest. |
| `tool.agent_update_busy` | A swap runs on this node. |
| `tool.agent_replace_failed` | A file step of the build or the flip failed. |
| `tool.agent_health_check_failed` | (in `install.error`) The new agent or a previously running managed proxy did not come up and verify ready. |
| `tool.agent_rollback_failed` | (in `install.error`) The previous version did not come back either. |
| `tool.agent_swap_start_failed` | (in `install.error`) The swap unit did not start; the previous version runs. |

## Proof (2026-12-07)

A throwaway Ubuntu 26.04 VM on Beast ran `nats-server -js`, the Hub from main and the agent under
`orbit-agent.service`, with a runtime folder holding a stand-in PHP build and the tarballs served over HTTPS. The node was
added through `POST /nodes`, and every action went through `POST /nodes/fleet-vm/actions` (Operation `node.action`, a
JetStream order and receipt):

1. `tool.install` v1, the version laid down at bootstrap: `unchanged`, markers written.
2. `tool.converge` to v2: `swapping`, then a heartbeat with `runtime_version: v2` and `install.outcome: installed`. v2's PHP
   build is the same inode as v1's; PHP runs through `current`.
3. `tool.update` to a version whose binary exits at once: the heartbeat showed `rolled_back` with
   `tool.agent_health_check_failed`; `current` and the running binary were back on v2 about 36 s later.
4. `tool.update` v2 again: `unchanged`. A wrong digest: `tool.release_checksum_mismatch`, no new folder.
5. `tool.remove`: `tool.core`.

The container-agent restart is covered by unit tests only: the VM had no network to install Incus.


## Fan-out clone proof

On a Sabre or Shark clone, install and update a checksummed release Tool through `orbit-proxy`. Confirm that the relay
receives the HTTPS CONNECT request and the static `NO_PROXY` entries still reach local services. Force a Process check
failure after removing the previous binary from the clone. The new link must still resolve to an executable.

Publish a signed apt repository, then fail its index refresh during a replacement. Verify that the source, keyring,
preferences, and root-only login are restored. Converge Tools from that repository and from a working source. Verify the
Hub records the repository failure and the working Tool result. Move a Tool to another repository and then to the
default archive. Confirm that only packages still owned on the previous source retain their preferences.

Compare the shared agent CLI Tool records and the binaries reported by the clone with these tested versions:

| Tool | Version |
| --- | --- |
| Claude Code | `2.1.337` |
| Codex | `0.174.0` |
| Grok CLI | `1.0.106` |
| agy | `1.5.26` |

Avoid Claude Code `2.1.333` through `2.1.336` and defer `2.1.339`. Upgrade agy from `1.5.25` with
`AGY_CLI_DISABLE_AUTO_UPDATE=true` still set in the Conn unit. Never run `grok update --channel unified`.
