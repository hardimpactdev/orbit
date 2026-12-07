# Slice 2 flows: Gateway → NATS → agent

Internal design pages for Nick's review. They are not in the docs navigation.

Each page copies Orbit's own chart for the flow and keeps its steps, order and checks. Swamp, ssh and Ansible become agent
orders over NATS. Every other change is marked `deviation:` with its reason. Each page also lists review notes (mistakes or
gaps in Orbit's chart), open questions with a recommendation, and how Omega's built code compares.

Order names reuse Orbit's agent primitives on main (`apps/agent/crates/executor-core/src/action.rs`) and the orders
gateway-rust already sends (branch `feat/gateway-rust-migration`). **(new)** marks a primitive Omega must add.

| Flow | Page | Orbit chart copied |
| --- | --- | --- |
| Create the default Instance (the seed) | [create-default.md](create-default.md) | `docs/cli/instance/container/create-default.mmd` |
| Deploy the default and retake the seed | [deploy-default.md](deploy-default.md) | `docs/cli/instance/container/deploy-default.mmd` |
| Production: create, deploy, roll back | [production.md](production.md) | `create-production.mmd`, `deploy-production.mmd`, `rollback-production.mmd` |
| Database server, database, user, attach | [database.md](database.md) | `docs/cli/database/{server-create,create,user-create}.mmd` |
| Websocket app setup (Reverb) | [websocket.md](websocket.md) | `docs/cli/websocket/app-create.mmd` |
| Role add, converge, remove | [roles.md](roles.md) | `docs/cli/node/role-{add,converge,remove}.mmd` |

## Deviations common to every page

- HTTP/MCP caller lane, no CLI: Omega has no CLI.
- No node-access check by WireGuard identity: Omega has bearer auth only.
- The Gateway records each Operation's steps and sends one order per step over NATS (Orbit's ADR 0271 state machine), instead
  of starting one Swamp run.
- Plain Orbit names, except Omega's own Incus project and pool on Beast (`omega-instances`, a new dataset of the fast pool).
- Production uses release containers, as Orbit does.

## Open questions

Across all flows:

1. **Long orders and restarts.** Omega sends one NATS request and waits (30 s, or 20 to 30 minutes for instance and role
   actions); a Gateway restart marks the Operation failed. Deploy steps and builds run longer.
   *Recommendation:* adopt ADR 0271 now: orders on a JetStream stream per node, receipts on their own stream, the Gateway
   advances on each receipt, and the agent journals each (Operation, step) result so a resend answers the stored result.
2. **Primitives or whole actions.** Omega's `AGENTS.md` says the agent carries out whole actions such as `instance.create`.
   Orbit's ADR 0271 (N3) says one primitive per resource, composed by the Gateway.
   *Recommendation:* Orbit's rule, as these pages draw it. Reuse Orbit's primitives and add only the few marked **(new)**.
   Update `AGENTS.md` if Nick agrees.

Per flow (details on each page):

| Flow | Question | Recommendation |
| --- | --- | --- |
| create-default | Phpactor index before the seed | Leave out of slice 2; add it as its own order later |
| deploy-default | Automatic deploys | Ship manual `instance:deploy` first; add the per-minute policy after |
| deploy-default | Clones during a deploy | Keep Orbit's refusal (`instance.default_seed_in_flight`) |
| production | `instance:create` or `instance:clone` | `instance:create` on app-prod now; `instance:clone` with the migration |
| production | Upstream file and Omega's site render | Keep `upstream.caddy` as the switch's file; the Route render only imports it |
| production | TLS for the production site | Same as dev sites (Route family) |
| database | Server made by the role or by `database:server:create` | Follow Orbit: role installs Docker, the command runs the server |
| database | Server listens on `127.0.0.1` | Bind the node's private address and the bridge gateway; add the container ACL rule on attach |
| database | `.env` on add or on `env:sync` | Write on add (slice 2); stored keys stay the source |
| database | Credentials in orders | Accept inside the nested fleet; seal before Beast carries database work |
| websocket | Runtime reports | Accept the agent's signed check for slice 2 |
| websocket | Reverb on the Instances' own node | Let 8443 accept the bridge, guarded by the container ACL |
| websocket | One node after another | Apply in parallel, record each node's revision |
| roles | One action per role or orders per phase | Orders per phase, so failures name the phase and converges skip by digest |
| roles | Pool on Beast | The Gateway names the parent dataset; the agent creates dataset and pool when absent |
| roles | Caddy port on Beast | Role setting `caddy_http_port`; the old Orbit's Caddy forwards `*.omega` to it |

## Built code: the largest gaps

- `instance.create` is one action that refuses an existing container, so a failed create cannot resume; the seed is taken
  without `next-` and without the seed manifest.
- No deploy of a dev default and nothing of the production release flow beyond host preparation.
- The database server is made by the role and listens on `127.0.0.1`, out of reach of Instance containers.
- No `instance:database:add` or `instance:websocket:add`.
- No `node.role_converge`; one action per role.
