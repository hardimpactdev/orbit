# Swamp

`swamp/` is a Swamp repository with one workflow, `node-bootstrap`. Over SSH, it sets up a Linux node for Orbit the way Orbit's node add does, then the agent does the rest. Proofs come here later.

## What node-bootstrap does

Every step is idempotent. Below, `<p>` is the `name_prefix` input (default `orbit`) and `<u>` is `login_user` (default `orbit`).

1. Checks the inputs.
2. Connects as `ssh_user`: `root` on a fresh node, like Orbit's node add. It uses sudo only when `ssh_user` is not root.
3. Creates `<u>` with home `/home/<u>` and a bash shell, and adds `public_key` to its `authorized_keys`. An existing `<u>` is reused as it is.
4. Writes `/etc/sudoers.d/<p>-<u>` with `<u> ALL=(ALL) NOPASSWD: ALL`, mode 0440, after `visudo -cf` accepts it.
5. Proves the login user: it opens a new SSH connection as `<u>` with `ssh_identity_file` and runs `sudo -n true`.
6. Installs `gnupg` when dpkg does not list it as installed (held counts as installed). Signed apt repositories need it, and the stock Ubuntu 26.04 image lacks it.
7. Requires `/opt/<p>-runtime/current/bin/orbit-agent` (see below). It never downloads or copies the binary.
8. Installs `nats_credentials_file`, the node's NATS nkey seed from node add, as `/etc/<p>/nats.nkey` (root, mode 0600) with `@swamp/cfgmgmt/copy_file`. Swamp records only the file's path and SHA-256. The agent refuses a seed file anyone but root can read.
9. Writes `/etc/<p>/agent.env` (mode 0600) with `ORBIT_NATS_URL`, `ORBIT_NATS_CREDENTIALS=/etc/<p>/nats.nkey`, `ORBIT_NODE`, `ORBIT_SUBJECT_PREFIX`, `ORBIT_AGENT_UNIT=<p>-agent.service`, `ORBIT_NAME_PREFIX=<p>` (the agent names its units, roles, folders and firewall table with it), `ORBIT_HTTP_PORT` and `ORBIT_HTTPS_PORT`.
10. Installs, enables and starts `<p>-agent.service`: root, `ExecStart=/opt/<p>-runtime/current/bin/orbit-agent`, `Restart=always`. It restarts the unit when the credentials, the env file or the unit changed, then checks it stays active for 4 seconds.
11. Disables root SSH login, as the last step and only after step 5 passed. Skipped when `harden_ssh` is `false`. It installs `/etc/ssh/sshd_config.d/01-<p>.conf` (`PermitRootLogin no`) only when `sshd -t` passes, `sshd -T` shows root login off, and `<u>` can still log in by key alone. Otherwise it restores the old state and fails. It reloads sshd only when the file changed.

Later runs connect as `<u>` (`"ssh_user": "orbit"`). Every step uses the official `@swamp/cfgmgmt` extension, pinned in `extensions/models/upstream_extensions.json`.

## The runtime folder

The agent binary lives in the runtime folder, like every tool in Orbit's `/opt/orbit-runtime`:

```
/opt/<p>-runtime/
  <version>/bin/orbit-agent   one complete version per folder
  current -> <version>        the version in use
```

On a host, Beast now and later Shark and Sabre, the host fills the folder. Before the first run, it holds one version with only `bin/orbit-agent`. Once the node has app-dev (or websocket), the agent builds each new version itself, with PHP, Composer and a copy of the running agent binary, and flips `current` to it, so `current/bin/orbit-agent` never goes away. Removing a role leaves the folder in place. Each Instance container mounts it read-only at the same path, so the same unit runs in a container and on a real node. To update, put a new version next to the old one, flip `current` to it, and restart `<p>-agent.service` on the host and in each container. Every container sees the new binary at once, because they all read the host's folder. A real node runs the agent from its own runtime folder, filled the same way.

## Orbit files followed

From `hardimpactdev/orbit` (the `main` checkout at `588b50cf5c3e`):

- `swamp/ansible/operation-node-add.yml`: first run as the bootstrap user, become only when it is not root; `ansible.builtin.user` with a bash shell and a home; the sudo rule validated by `visudo -cf`; the agent unit started and restarted on change.
- `apps/gateway/app/Domain/Nodes/NodeEnrollmentPolicy.php`: the login user defaults to `orbit` and the bootstrap user to `root`.
- `apps/gateway/app/Domain/Nodes/NativeNodeEnrollmentInput.php`: the sudo rule path `/etc/sudoers.d/orbit-<user>` and content `<user> ALL=(ALL) NOPASSWD: ALL`.
- `apps/gateway/app/Infrastructure/Nodes/NodeAgentSshExecutor.php`: the agent unit runs as root with `Restart=always` and `RestartSec=2`.
- `apps/gateway/app/Domain/Instances/InstanceHostIntent.php` (`RuntimeFolder = '/opt/orbit-runtime'`), `swamp/ansible/tasks/instance-folder.yml` (versions, the `current` flip, restarts after a flip) and `swamp/ansible/tasks/instance-host.yml` (the read-only `orbit-runtime` disk device at the same path in every container).

Where Orbit has no way of its own:

- Orbit never disables root SSH login. Step 11 and its lockout checks are this workflow's own. It sets only `PermitRootLogin no`; like Orbit, it leaves password login as the node has it.
- Orbit installs its node agent at `/usr/local/bin/orbit-agent` with `get_url`. Here the agent runs from the runtime folder instead, as the tools in Orbit's Instance containers do.
- Orbit's unit also sets sandboxing options (`ProtectSystem=strict` and others) tied to its own paths. This unit leaves them out until the agent's paths are known.

## Inputs

| Input | Required | Meaning |
| --- | --- | --- |
| `host` | yes | Node address. |
| `ssh_port` | no | Default 22. |
| `ssh_user` | no | Default `root`, for a fresh node. Pass the login user on later runs. |
| `ssh_identity_file` | yes | Private key the workflow connects with, on the machine that runs Swamp. |
| `public_key` | yes | The public half of `ssh_identity_file`, one line. Step 5 logs in with it. |
| `login_user` | no | Default `orbit`. Never `root`. |
| `node` | yes | Node name, one NATS subject token: letters, digits, `_` and `-`. |
| `nats_url` | yes | `nats://`, `tls://`, `ws://` or `wss://` URL. |
| `nats_credentials_file` | yes | File with the node's NATS nkey seed, on the machine that runs Swamp: `credentials.nats_seed` from node add (`POST /api/v1/nodes`) or new credentials (`POST /api/v1/nodes/<node>/credentials`). No spaces or quotes in the path. |
| `name_prefix` | no | Default `orbit`. Names `/opt/<p>-runtime`, `/etc/<p>`, the unit, the sudo rule and the sshd drop-in. Up to 32 lowercase letters, digits and `-`; starts with a letter, does not end with `-`. |
| `subject_prefix` | no | Default `orbit`. NATS subject prefix (`ORBIT_SUBJECT_PREFIX`). Must match the Gateway. |
| `http_port` | no | Default 80. Port the node's Caddy serves HTTP on (`ORBIT_HTTP_PORT`). |
| `https_port` | no | Default 443. Port the node's Caddy serves HTTPS on (`ORBIT_HTTPS_PORT`). Not the same as `http_port`. |
| `harden_ssh` | no | Default `true`. `false` skips step 11, so root login stays as the node has it. |

The first connection accepts the node's host key (`StrictHostKeyChecking=accept-new`).

## Running next to the current Orbit

On a node shared with the running Orbit, pass `"name_prefix": "orbit-omega"` and `"subject_prefix": "omega"`. That gives `/opt/orbit-omega-runtime/current/bin/orbit-agent`, `/etc/orbit-omega/agent.env`, `orbit-omega-agent.service`, `/etc/sudoers.d/orbit-omega-orbit` and `01-orbit-omega.conf`.

The login user stays `orbit`. The running Orbit already created that user, so the workflow reuses it and adds only `public_key` to its `authorized_keys`. It does not create a second login user. Where the running Orbit logs in as another user (such as `nckrtl` on Sabre and Shark), connect as that user and pass it as `login_user` too.

Also pass `"harden_ssh": false`: the running Orbit's keys are still in root's `authorized_keys`, so this workflow leaves root login alone. Pass `http_port` and `https_port` that the running Orbit's Caddy does not use, so both can serve.

## Run

Swamp needs a signed-in account (`swamp auth login`). Use the version in `.swamp.yaml`. From `swamp/`:

```sh
cat > /tmp/app-dev.json <<'EOF'
{
  "host": "10.20.0.11",
  "ssh_identity_file": "/home/me/.ssh/id_ed25519",
  "public_key": "ssh-ed25519 AAAA... orbit",
  "node": "app-dev",
  "nats_url": "nats://10.20.0.1:4222",
  "nats_credentials_file": "/home/me/app-dev.nkey"
}
EOF
swamp workflow run node-bootstrap --stdin < /tmp/app-dev.json
```

`swamp workflow evaluate node-bootstrap --input key=value ...` shows the rendered steps without connecting.

## Check

On Linux with a signed-in Swamp, from `swamp/`:

```sh
swamp workflow validate
python3 -m unittest -v tests/test_node_bootstrap.py
ORBIT_TEST_DOCKER=1 python3 -m unittest -v tests/test_node_bootstrap.py
```

The tests render the workflow with the default prefix and with the shared-node prefixes. They check the env file, the users and sudo rule, the step order, the runtime path, the sshd drop-in (`sshd -T`) and the unit (`systemd-analyze verify`), and that bad inputs stop the run before any SSH step.

With `ORBIT_TEST_DOCKER=1` they also use throwaway Ubuntu 24.04 containers:

- The SSH hardening step alone: it applies once, then stays unchanged. It rolls back when key login would break or an earlier drop-in wins.
- The whole workflow through Swamp, against a container that runs sshd, accepts root by key and mounts a runtime folder read-only. A `systemctl` stand-in replaces systemd. A first run as root ends with root login refused and `orbit` able to log in and run sudo. A second run as `orbit` succeeds and does not reload sshd. When `orbit` cannot log in, or the runtime folder lacks the agent, the run stops before step 11 and root login still works. The first run installs `gnupg`; the second, with `gnupg` held and `apt-get` failing, leaves it as it is.

Set `SWAMP=/path/to/swamp` to use a binary that is not on `PATH`.
