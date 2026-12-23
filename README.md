# Orbit and Conn

Orbit manages a fleet through its Gateway HTTP API and MCP tools. You can install and operate Orbit independently. Conn runs coding-agent threads on Conn Server, with native Desktop and iPhone clients. Connect Conn to Orbit when a thread needs a Project or Instance managed by the Gateway.

## Documentation

| I want to… | Orbit | Conn |
| --- | --- | --- |
| Get started | [Use Orbit](docs/index.mdx) · [Create a Project and Instance](docs/guides/first-project-and-instance.mdx) | [Use Conn](conn/docs/index.mdx) · [Connect a client](conn/apps/server/README.md#pair-a-client) |
| Understand the architecture | [Gateway, agents and Nodes](docs/architecture.mdx) | [Server, shared core and clients](conn/docs/architecture.mdx) |
| Integrate a client | [Gateway HTTP API](docs/api/overview.mdx) · [MCP tools](docs/api/mcp/tools.mdx) · [Live events](docs/concepts/live-events.mdx) | [Server wire protocol](conn/docs/reference/wire-protocol.mdx) · [MCP tools](conn/docs/reference/mcp-tools.mdx) |
| Follow work across products | [Follow an Operation](docs/guides/follow-an-operation.mdx) · [Get an Instance session](docs/api/conn/environment-session.mdx) | [Start a thread on an Orbit Project](conn/docs/flows/orbit-project-thread.mdx) |
| Deploy or recover | [Fleet releases](docs/concepts/fleet-releases.mdx) · [Roll back an Instance](docs/api/instance/rollback.mdx) | [Server releases](conn/apps/server/README.md#upkeep) · [Recover thread state](conn/docs/concepts/threads-and-engine.mdx) |

Repository links above open the documentation at the revision you are reading. The sites have separate navigation and URL roots. For an existing Orbit source link, use the same path here. For a path from the public Conn repository, add `conn/` (for example, `docs/reference/wire-protocol.mdx` becomes `conn/docs/reference/wire-protocol.mdx`). Existing site bookmarks still use the corresponding site's page path.

For contributor checks and release ownership, see [verifying a cross-product change](monorepo/README.md). Public sources and release assets are available from [Orbit](https://github.com/hardimpactdev/orbit) and [Conn](https://github.com/nckrtl/conn).

## Orbit

```
crates/gateway   HTTP API, MCP, SQLite (WAL), auth; runs on the gateway node's host
crates/agent     orbit-agent: observer/ and executor/ in one binary
crates/agent/assets
                 configuration templates the agent embeds and installs on a node
crates/proto     NATS subjects (<prefix>.agent.<node>.*) and shared message types
crates/incus, crates/host, crates/git, crates/docker
                 executor libraries that the agent's actions call
swamp/           declarative operation & endpoint proofs (Swamp does not operate the fleet)
node/            the map of what the agent installs on a node
docs/            Mintlify docs site
docs/flows/      one Mermaid flow chart per operation (<family>/<command>.mmd), with build.py and check.py
dev/             sync, build and restart scripts
```

## How a feature is built

Every Orbit feature and behavior change goes through four stages, in this order:

1. **Discuss.** Agree the behavior first: terms, ownership, and what happens in normal use, failure, recovery, and removal.
2. **Get the Mermaid flowchart right.** Draw or correct the operation's chart in `docs/flows/<family>/<command>.mmd`. The chart is the contract for the next two stages.
3. **Implement.** Build what the chart shows. When the code must differ from the chart, correct the chart first.
4. **Prove via a reproducible Swamp workflow.** Add or update the proof cases in `swamp/proof/<family>/<command>.cases.yaml` and run them with the `proof-verify` Swamp workflow on a fan-out clone.

```sh
python3 docs/flows/build.py     # stage 2: write docs/flows-data/<area>.js from the charts placed on docs pages
python3 docs/flows/check.py     # stage 2: the data is current, the renderer draws every line, proofs name real charts
swamp workflow run proof-verify --repo-dir swamp \
  --input host=beast --input clone=<clone> --input command=<family>:<command>     # stage 4
```

Run the proof from the repository root with the Swamp release listed in `swamp/.swamp.yaml`. [AGENTS.orbit.md](AGENTS.orbit.md) holds the rules for each stage, and [swamp/proof/README.md](swamp/proof/README.md) the proof commands.

## Run it locally

Use an isolated Orbit development environment for this example. Put a `nats-server` binary (any recent release) in the git-ignored `.local/` folder. NATS admits no anonymous client: the Gateway connects with a key derived from `ORBIT_NATS_SEED`, and every agent with the nkey node add issued it. Set `ORBIT_WIREGUARD_CIDR` to your WireGuard network and use a non-loopback WireGuard address assigned to this host for `ORBIT_SERVING_ADDRESS`. Replace the example network and address with your own before starting the Gateway.

```sh
cargo build
umask 077
cat > .local/gateway.env <<EOF
APP_KEY=base64:$(head -c 32 /dev/urandom | base64)
ORBIT_NATS_SEED=base64:$(head -c 32 /dev/urandom | base64)
ORBIT_WIREGUARD_CIDR=10.44.0.0/24
ORBIT_SERVING_NODE=local
ORBIT_SERVING_ADDRESS=10.44.0.1
ORBIT_DB=.local/orbit.db
ORBIT_LISTEN=10.44.0.1:8080
EOF
set -a; . .local/gateway.env; set +a
{ echo 'listen: 127.0.0.1:4222'; echo 'jetstream { store_dir: .local/nats }'; ./target/debug/orbit-gateway nats-config; } > .local/nats.conf
.local/nats-server -c .local/nats.conf &
./target/debug/orbit-gateway &
```

`orbit-gateway nats-config` prints the `accounts` and `authorization` blocks of `nats.conf`: the Gateway's public user key and the auth callout's issuer. It holds no secret.

Configuration comes from environment variables:

| Variable | Read by | Default |
| --- | --- | --- |
| `ORBIT_NATS_URL` | Gateway, agent | `nats://127.0.0.1:4222` |
| `ORBIT_SUBJECT_PREFIX` | Gateway, agent (must match) | `orbit` |
| `ORBIT_WIREGUARD_CIDR` | Gateway | required. The network CIDR for WireGuard peer identity, such as `10.44.0.0/24`. |
| `ORBIT_SERVING_NODE` | Gateway | none; node name of the Gateway's serving host (set together with `ORBIT_SERVING_ADDRESS` to record it with control-plane authority) |
| `ORBIT_SERVING_ADDRESS` | Gateway | none. Set it with `ORBIT_SERVING_NODE` to a non-loopback host address inside `ORBIT_WIREGUARD_CIDR`. |
| `ORBIT_NATS_SEED` | Gateway | required; `base64:` and 32 random bytes. The Gateway's NATS user and the auth callout's issuer come from it (see "NATS authentication and sealed orders") |
| `APP_KEY` | Gateway | required; encrypts every stored secret (see "Gateway database") |
| `APP_PREVIOUS_KEYS` | Gateway | none; old keys during a rotation, comma-separated |
| `ORBIT_DB` | Gateway | `orbit.db` |
| `ORBIT_LISTEN` | Gateway | `127.0.0.1:8080` |
| `ORBIT_GATEWAY_HOSTS` | Gateway | none; more DNS names the Gateway is reached by, comma-separated. The API and MCP refuse a request whose `Host` is a name other than `localhost`, `gateway.<ORBIT_DOMAIN_SUFFIX>`, the host of `ORBIT_GATEWAY_RELEASE_URL` or one of these (`403 peer.origin_forbidden`); an IP address always passes. This stops DNS rebinding. |
| `ORBIT_NODE_ADD_TIMEOUT_SECS` | Gateway | `600` |
| `ORBIT_HIBERNATION_CONTAINER_SLEEP` | agent | `false`; `true` lets idle development Instances sleep by themselves |
| `ORBIT_HIBERNATION_IDLE_SECONDS` | agent | `3600`; how long a development Instance is idle before it sleeps |
| `ORBIT_HIBERNATION_SWEEP_SECONDS` | agent | `600` (at least `60`); how often the agent checks for idle Instances |
| `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP` | agent | Comma-separated Instance IDs that never sleep by themselves |
| `ORBIT_NAME_PREFIX` | Gateway, agent | `orbit` |
| `ORBIT_AGENT_NATS_URL` | Gateway (written into each node's agent config) | `ORBIT_NATS_URL` |
| `ORBIT_SSH_KEY_DIR` | Gateway | `/etc/<ORBIT_NAME_PREFIX>/ssh` |
| `ORBIT_REALTIME_URL` | Gateway | none; the NATS URL API clients subscribe to record events on (`realtime:show`, see `dev/hud-api.md`) |
| `ORBIT_NODE` | agent | required |
| `ORBIT_NATS_CREDENTIALS` | agent | required; the file with the node's NATS nkey seed, owned by the agent's user, mode 0600 |
| `ORBIT_AGENT_UNIT` | agent | `orbit-agent.service` |
| `ORBIT_AGENT_JOURNAL` | agent | `/var/lib/<ORBIT_NAME_PREFIX>/agent/journal` |

Agents put their heartbeat into the JetStream KV bucket `<prefix>_presence` (max age 15 s, key `<node>`, subject `$KV.<prefix>_presence.<node>`) every 5 s, and their node state into `<prefix>_node_state` (max age 75 s, subject `$KV.<prefix>_node_state.<node>`; see `dev/converge-contract.md`). The Gateway makes both buckets at start, seeds its view from them before it resumes Operations or serves a request, and follows them with a KV watch. A node is online from a presence put until 15 s after it; one in-memory timer for the nearest deadline takes a node offline, and each change sends one `node.updated`. Actions travel over NATS JetStream (start `nats-server` with `-js`): the Gateway publishes one order per action on `<prefix>.agent.<node>.orders` and the agent answers with a receipt on `<prefix>.agent.<node>.receipts`. The agent keeps a results journal (`ORBIT_AGENT_JOURNAL`, default `journal` in its state folder), so a resent order never runs twice.

## Add a node

Every `node:add` request needs the node's unique `wireguard_ip` inside `ORBIT_WIREGUARD_CIDR`. By default the Gateway starts an SSH bootstrap that installs and starts `orbit-agent`. Set `agent: false` to register an operator device without SSH setup or roles.

For an agent node, the Gateway needs these files.

- `<ORBIT_SSH_KEY_DIR>/gateway`: the Gateway's private SSH key (no passphrase, readable only by the Gateway). The login user gets its public half. A request may name another key in the same folder with `ssh_key`; it never carries a key.
- `/opt/<prefix>-agent/current/bin/orbit-agent`: the agent binary in the Gateway's agent folder.

The node needs SSH as `ssh_user` (default `root`, as on a fresh server) by that key. Pin its host key with the fingerprint that `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` prints on the node:

```sh
J='Content-Type: application/json'; B=http://$ORBIT_SERVING_ADDRESS:8080/api/v1
curl -H "$J" -d '{"name":"app-dev","host":"10.0.0.12","wireguard_ip":"10.44.0.12","ssh_host_fingerprint":"SHA256:...","roles":["app-dev"]}' $B/nodes
```

| Input | Default | Meaning |
| --- | --- | --- |
| `name` | required | Node name, one NATS subject token. |
| `wireguard_ip` | required | Unique host address inside the Gateway's WireGuard CIDR. |
| `agent` | `true` | Set to `false` to record an operator device. |
| `platform` | `linux` | Linux for agent nodes. Operator devices can use `linux`, `macos`, or `ipados`. |
| `host` | required for agent nodes | The SSH host as a DNS name or IP address. Operator devices use `wireguard_ip`. |
| `ssh_host_fingerprint` | required for agent nodes | `SHA256:...` of the node's ed25519 host key. |
| `ssh_port` | 22 | |
| `ssh_user` | `root` | The bootstrap user. Any other user runs the script through `sudo -n`. |
| `ssh_key` | `gateway` | A key in `ORBIT_SSH_KEY_DIR` that `ssh_user` accepts. |
| `login_user` | `orbit` | Gets the Gateway's key and passwordless sudo. Never `root`. |
| `http_port`, `https_port` | 80, 443 | The ports the node's Caddy serves on (`ORBIT_HTTP_PORT`, `ORBIT_HTTPS_PORT`). |
| `harden_ssh` | `true` | `false` leaves root SSH login as the node has it. |
| `instance_proxy` | none | `http://<host>:<port>`: the egress proxy the node's Instance containers (and the Instance image build) reach the internet through. Written as `ORBIT_INSTANCE_PROXY`. Containers have no DNS of their own. |
| `roles` | none | Roles to add once the node is set up. |

The `node.add` Operation:

1. Reads the node's ed25519 host key with `ssh-keyscan` and stops unless it matches `ssh_host_fingerprint`. The session trusts that key alone.
2. Runs one SSH session. Every step is idempotent, so a repeat or a node.add resumed after a Gateway restart is safe:
   - creates `login_user` with a home and bash, or reuses an existing one, and adds the Gateway's public key to its `authorized_keys`;
   - writes `/etc/sudoers.d/<prefix>-<login_user>` with `<login_user> ALL=(ALL) NOPASSWD: ALL` once `visudo -cf` accepts it;
   - uses `/opt/<prefix>-agent/current/bin/orbit-agent` when it is there (a container that mounts its host's agent folder). Otherwise it receives the Gateway's binary over the same session, checks its SHA-256, puts it in `/opt/<prefix>-agent/<version>/bin` and points `current` at it;
   - installs the node's NATS nkey seed, which node.add issues just before (see "NATS authentication and sealed orders"), as `/etc/<prefix>/nats.nkey` (root, 0600). It travels on the session's stdin, never in a command argument, and the Gateway keeps only the public key;
   - writes `/etc/<prefix>/agent.env` (mode 0600, with `ORBIT_NATS_CREDENTIALS`) and `<prefix>-agent.service` (root, `Restart=always`, `RestartSec=2`), then enables and starts the unit, and restarts it when anything changed.
3. Waits for the agent's first presence put (it wakes on each presence change).
4. Sends the agent `node.setup`. The agent installs `gnupg` (signed apt repositories need it), checks that `login_user` can still log in by the Gateway's key and has its sudo rule, and with `harden_ssh` closes root SSH login with `/etc/ssh/sshd_config.d/01-<prefix>.conf` (`PermitRootLogin no`). The drop-in goes live only when `sshd -t` accepts it, the effective config refuses root, and `login_user` can log in by key alone; otherwise the old file comes back. Later node setup steps go in `node.setup` too.
5. Sends `role.add` for each requested role.

The result shows what the bootstrap and `node.setup` did, and `timings_ms` from the call to the end of the SSH step and to the first presence put. The Gateway ignores presence puts from node names it does not know.

### The agent folder

The agent runs from its own folder, next to the runtime folders and apart from them, as Orbit keeps `/opt/orbit-agent` next to `/opt/orbit-runtime`:

```
/opt/<prefix>-agent/
  <version>/bin/orbit-agent   one version per folder
  current -> <version>        the version in use
```

node:add puts the first version there. The agent Tool (`tool.update`) puts each new version next to the old one, flips `current` and restarts `<prefix>-agent.service`, and flips back when the new agent does not come up. No role writes or removes the folder. The runtime folders that roles build (`/opt/<prefix>-runtime` for app-dev, `/opt/<prefix>-production-runtime` for app-prod) hold PHP and Composer, which Instance containers mount read-only; they never hold the agent. A container that runs an agent mounts its host's agent folder read-only at the same path, so the same unit runs in a container and on a real node.

Calls that start work answer 202 with an Operation. Poll it with `GET $B/operations/<id>` until `poll_after_seconds` is null. Then:

```sh
curl $B/gateway/status
curl $B/nodes                      # ?limit=&cursor= (meta.next_cursor)
curl $B/nodes/local
curl -H "$J" -d '{"role":"database"}' $B/nodes/local/roles
curl $B/nodes/local/roles
curl -X DELETE $B/nodes/local/roles/database
curl $B/operations                 # ?node=&kind=&status=&limit=&cursor=
curl -X POST $B/nodes/local/converge                     # only what differs; {"full":true} runs all
curl -X POST $B/nodes/converge                           # every node at once; {"nodes":[...]} for some
curl -H "$J" -d '{"kind":"ping"}' $B/nodes/local/actions   # debugging
curl -X POST $B/nodes/local/credentials   # a new nkey seed; forgets the seal key
curl -X PATCH -H "$J" -d '{"platform":"macos"}' $B/nodes/local          # also name, wireguard_public_key
curl -H "$J" -d '{"force":true}' $B/nodes/local/roles/websocket/relocate
curl -H "$J" -d '{"action":"deny","port":"5432","source":"203.0.113.9"}' $B/nodes/local/firewall-rules
curl "$B/firewall-rules?node=local&live=true"   # rules with drift
curl -X DELETE $B/nodes/local/firewall-rules/1
curl -X DELETE $B/nodes/local
```

Processes are systemd units on a node, created and controlled through Operations:

```sh
curl -H "$J" -d '{"target_type":"node","target_id":"local","name":"ticker","runtime":"systemd","command":["/bin/sh","-c","while :; do date; sleep 1; done"]}' $B/processes
curl "$B/processes?target_type=node&target_id=local"
curl -X POST $B/processes/1/restart   # also start, stop
curl "$B/processes/1/logs?lines=20"
curl -X DELETE $B/processes/1
```

With `"target_type":"instance","target_id":<id>` the unit runs inside that Instance's container as `www-data`. `instance:create` records one Process per development Project process and starts it; `process:*` then acts on each one alone.

Roles are gateway, app-dev, app-prod, database, websocket, vpn and ingress. `role.add` installs a role's software on the node and `role.remove` removes what only that role owns. `node.remove` sends the agent `node.remove`; under systemd the agent then stops and disables its unit (`ORBIT_AGENT_UNIT`), and outside systemd it keeps running.

Tools are optional host packages (`apt`) and binary releases such as the Conn Server (`release`); the agent actions are `tool.install`, `tool.update`, `tool.remove`, `tool.converge`, `tool.apt_repository_add`, `tool.apt_repository_remove` and `tool.manager_list`, and the call `tool.scan` (see `docs/concepts/tools.mdx`). Host primitives the actions call live in `crates/host`.

To add an agent action, write one function in `crates/agent/src/executor/` and add one arm to `executor::dispatch`. Role installs go in `crates/agent/src/executor/role.rs`.

## Gateway database

The Gateway keeps its state in the SQLite file `ORBIT_DB`, in WAL mode, through laravel-rust. Its schema lives in
`crates/gateway/database/migrations`; the Gateway runs the migrations the file has not seen each time it starts and
records them in the `migrations` table.

Migrations only add: new tables, new columns, new indexes. A migration never drops or renames a table or column in place.
Then a rollback to the previous Gateway binary still runs on the current database file. The baseline migration replaced
the earlier rusqlite migrations once, before any real data existed.

### Secrets and APP_KEY

The Gateway never stores a password or other secret as plain text. Database passwords, database user passwords,
WebSocket app secrets, Instance `.env` values and Process and Project process specs (they hold environment values) are
laravel-rust `Encrypted<T>` columns: AES-256-CBC with a MAC, encrypted with `APP_KEY`, in Laravel's format. HTTP API
and MCP callers are identified by their WireGuard peer address and node access grants rather than a static API token;
any stored token would be kept as a SHA-256 hash. Operations never hold a secret: their input, result and error leave passwords and `.env` values out.
A secret that a running Operation needs and no record holds yet (a new database user's password, a rotated app's previous secret) sits in `operation_secrets`, encrypted the same way, until the Operation ends, as Orbit's execution
intent keeps it.

- **Where it lives.** `APP_KEY` is `base64:` followed by 32 random bytes, generated once
  (`echo "base64:$(head -c 32 /dev/urandom | base64)"`). It sits in the Gateway's environment file next to `ORBIT_NATS_SEED`
  (`/etc/orbit/gateway.env`, root, mode 0600), with a protected copy wherever the Gateway's other keys are kept. Never
  print it or put it in a command line.
- **Losing it loses every secret.** Without the key no stored password, app secret or `.env` value can be read again, and
  the Gateway fails on the first query that reads one. The key travels with the database: every backup, copy or move of
  the SQLite file (with its `-wal` and `-shm`) takes `APP_KEY` along, or the copy is useless.
- **Rotation.** Generate a new key. Put it in `APP_KEY` and move the old one to `APP_PREVIOUS_KEYS` (comma-separated
  when there are several), then restart the Gateway. Values the old key encrypted still read, and at start the Gateway
  encrypts each of them again with the new key (it logs how many). After that start the old key can leave
  `APP_PREVIOUS_KEYS`; keep it with the backups made before the rotation.

## NATS authentication and sealed orders

Ported from Orbit's ADR 0271 auth callout, with per-node nkeys in place of the WireGuard address:

- **Admission.** `nats.conf` lists only the Gateway's nkey user and hands every other connection to the Gateway's auth callout (`crates/gateway/src/nats_auth.rs`). The callout admits a plain NATS client only when it signs the server's nonce with the nkey node add issued to a node that still exists, and answers with a user JWT valid for one hour. It admits a WebSocket client only when it presents a 15-minute peer-bound grant from `POST /api/v1/realtime/auth`, with subscribe-only access to `<prefix>.events.>`. Anonymous clients, unknown keys, and leaf connections are refused. Node add issues the node's key and installs the seed over its SSH session; `POST /nodes/{node}/credentials` issues a new one and answers its seed once. The Gateway stores only the public key (`nodes.nats_key`).
- **Permissions.** A node's user may publish only `$JS.API.CONSUMER.INFO` and `MSG.NEXT` of its own `node-<node>` consumer, `$JS.ACK` of that consumer (acks and progress), its own `receipts`, `progress` and `logs.<node>.>` subjects, and raw puts of its own key in the presence and node state buckets (`$KV.<prefix>_presence.<node>`, `$KV.<prefix>_node_state.<node>`; no JetStream API on those buckets, no rollup, no per-message TTL). It may also publish into its own object out-bucket (`$O.<prefix>-out-<node>.>`) and ask the object relay (`<prefix>.agent.<node>.object`). It may subscribe only to its own inbox `_INBOX.<node>.>` (the agent sets that inbox prefix). Only the Gateway publishes orders. Websocket nodes also subscribe to `$KV.<prefix>_websocket_apps.>` and request snapshots on `<prefix>.agent.<node>.websocket_apps`. The app payloads are sealed to the websocket nodes, and snapshot replies go only to the requesting node’s inbox.
- **Objects.** Transfer exports, seed archives and database dumps move through two object store buckets per node, which only the Gateway makes (`crates/gateway/src/objects.rs`, `crates/proto/src/object.rs`). A node writes into `<prefix>-out-<node>` and has no JetStream read API on any bucket: the server sends a read's answer to whatever reply subject a request names, so reading its own stored bytes would let a node publish them on any subject. The Gateway checks the metadata of a node's object (its bucket and name, no link) and copies it into the receiving node's `<prefix>-in-<node>`; the node reads that through the Gateway's relay, which answers only on `_INBOX.<node>.>`.
- **Sealed orders.** An order carries `id`, `kind`, `expires_at` and `sealed`: its params as a libsodium sealed box to the node's X25519 seal key, bound to the id, kind, node and expiry (`crates/proto/src/seal.rs`). The agent makes the key on first start (`<state>/seal.key`, mode 0600) and sends the public half in every heartbeat; the Gateway records the first one and never changes it (`nodes.seal_key`). New credentials clear it, so the next heartbeat records the node's current key. An order whose box does not open is refused and never runs.
- **Restart.** The Gateway resumes every running Operation except `node.converge` and `fleet.converge` (they plan from node reports it keeps in memory), `database.write` and `database.import` (as in Orbit: the SQL is never stored, and the caller runs a read or import again) and the `tool.*` kinds. Each job builds its params from the database again, secrets from their encrypted columns, seals them for the node and sends the same order ids, so the agent's journal answers what already ran.
- **Not covered yet.** Receipts are not sealed. Objects are not sealed either; the buckets keep them apart.
