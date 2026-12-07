# Swamp

`swamp/` is a Swamp repository with one workflow, `node-bootstrap`. Over SSH, it makes a fresh Linux node ready for Orbit Omega, then the agent does the rest. Proofs come here later.

## What node-bootstrap does

Every step is idempotent. A second run changes nothing and restarts nothing.

1. Checks the inputs. It refuses `root` as the SSH user, because step 3 disables root login.
2. Creates the system user `orbit-omega` (home `/var/lib/orbit-omega`) and adds the given public key to its `authorized_keys`.
3. Hardens SSH with `/etc/ssh/sshd_config.d/01-orbit-omega.conf`: no root login, no password or keyboard-interactive login. It installs the file only when `sshd -t` passes and `sshd -T` shows that the connecting user can still log in by key alone. Otherwise it restores the old state and fails. It reloads sshd only when the file changed.
4. Installs `orbit-omega-agent` to `/opt/orbit-omega/bin/` from a URL (`@swamp/cfgmgmt/fetch`) or a local file (`@swamp/cfgmgmt/copy_file`). Writes `/etc/orbit-omega/agent.env` (mode 0600) with `OMEGA_NATS_URL` and `OMEGA_NODE`.
5. Installs, enables and starts `orbit-omega-agent.service` (runs as root, `Restart=on-failure`). Restarts it when the binary, env file or unit changed.
6. Checks that the unit is active and does not restart within 4 seconds. The agent exits when it cannot reach NATS, so this also proves the NATS URL works.

It touches no old Orbit user, file or unit. Every step uses the official `@swamp/cfgmgmt` extension, pinned in `extensions/models/upstream_extensions.json`.

## Inputs

| Input | Required | Meaning |
| --- | --- | --- |
| `host` | yes | Node address. |
| `ssh_port` | no | Default 22. |
| `ssh_user` | yes | User the workflow connects as. Needs passwordless sudo. Not `root`. |
| `ssh_identity_file` | yes | Private key for `ssh_user`, on the machine that runs Swamp. |
| `node` | yes | Node name, one NATS subject token: letters, digits, `_` and `-`. |
| `nats_url` | yes | `nats://`, `tls://`, `ws://` or `wss://` URL. |
| `agent_source` | yes | `http(s)://` URL or absolute local path of the agent binary. |
| `agent_sha256` | no | SHA-256 of the binary at a URL. Without it, an existing binary counts as current and is not replaced. |
| `orbit_omega_public_key` | yes | One public key line for the `orbit-omega` user. |

The first connection accepts the node's host key (`StrictHostKeyChecking=accept-new`).

## Run

Swamp needs a signed-in account (`swamp auth login`). Use the version in `.swamp.yaml`. From `swamp/`:

```sh
cat > /tmp/app-dev.json <<'EOF'
{
  "host": "10.20.0.11",
  "ssh_user": "ubuntu",
  "ssh_identity_file": "/home/me/.ssh/id_ed25519",
  "node": "app-dev",
  "nats_url": "nats://10.20.0.1:4222",
  "agent_source": "/home/me/omega/target/release/orbit-omega-agent",
  "orbit_omega_public_key": "ssh-ed25519 AAAA... orbit-omega"
}
EOF
swamp workflow run node-bootstrap --stdin < /tmp/app-dev.json
```

`swamp workflow evaluate node-bootstrap --input key=value ...` shows the rendered steps, including the sshd drop-in, unit file and env file, without connecting.

## Check

On Linux with a signed-in Swamp, from `swamp/`:

```sh
swamp workflow validate
python3 -m unittest -v tests/test_node_bootstrap.py
OMEGA_TEST_DOCKER=1 python3 -m unittest -v tests/test_node_bootstrap.py
```

The tests render the workflow and check the env file, the sshd drop-in (`sshd -T`), the unit (`systemd-analyze verify`) and that bad inputs stop the run before any SSH step. With `OMEGA_TEST_DOCKER=1` they also run the SSH hardening step in throwaway Ubuntu containers: it applies once, then stays unchanged, and it rolls back when key login would break or an earlier drop-in wins. Set `SWAMP=/path/to/swamp` to use a binary that is not on `PATH`.
