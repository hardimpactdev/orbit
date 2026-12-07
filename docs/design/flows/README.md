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
- The Gateway sends one order per whole action (for example `instance.create`) over NATS JetStream, instead of starting one
  Swamp run. The step lists on these pages are the inside of that action, run by the agent.
- Plain Orbit names, except Omega's own Incus project and pool on Beast (`omega-instances`, a new dataset of the fast pool).
- Production uses release containers, as Orbit does.

## Decided

1. **Long orders and restarts.** Decided (Nick, 2026-12-07): JetStream orders and receipts as in Orbit's ADR 0271. Each
   whole action is one order on the node's `ORDERS` stream and one receipt on the receipts stream. The agent keeps a results
   journal, so a resent order gets the stored answer and does not run twice. The agent sends progress acknowledgements
   during long steps, so a running step is not resent. A Gateway restart no longer fails running work. This replaces the
   plain request/reply with 30 s, 20 min and 30 min waits.
2. **Primitives or whole actions.** Decided (Nick, at the start): the agent carries out whole actions such as
   `instance.create`, as Omega's `AGENTS.md` says. Orbit's one-primitive-per-resource rule (ADR 0271, N3) is dropped as the
   cause of Orbit's slow migration. Where a page lists small orders, they are steps inside one whole action unless the page
   says a step must stay separate. `AGENTS.md` stays as it is.

## Open questions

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
- The Gateway uses plain NATS request/reply with fixed waits, so a restart fails running work; it must move to JetStream
  orders, receipts and an agent results journal.
