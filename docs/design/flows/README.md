# Slice 2 flows: Hub → NATS → agent

Internal design pages for Nick's review. They are not in the docs navigation.

> **Written before `orbit-bus`.** These pages show the design as it was decided on 2026-12-07, with NATS as the message bus. Orders now travel as signed calls over Orbit's own bus, and nothing is stored in between: see [the charter](../architecture-charter.md) and [the operation chart](../../flows/architecture/operation.mmd). The steps inside each action still hold.

Each page copies Orbit's own chart for the flow and keeps its steps, order and checks. Swamp, ssh and Ansible become agent
orders over NATS. Every other change is marked `deviation:` with its reason. Each page also lists review notes (mistakes or
gaps in Orbit's chart), the decided questions, and how Omega's built code compares.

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
- The Hub sends one order per whole action (for example `instance.create`) over NATS JetStream, instead of starting one
  Swamp run. The step lists on these pages are the inside of that action, run by the agent.
- Plain Orbit names, except Omega's own Incus project and pool on Beast (`omega-instances`, a new dataset of the fast pool).
- Production uses release containers, as Orbit does.

## Decided

1. **Long orders and restarts.** Decided (Nick, 2026-12-07): JetStream orders and receipts as in Orbit's ADR 0271. Each
   whole action is one order on the node's `ORDERS` stream and one receipt on the receipts stream. The agent keeps a results
   journal, so a resent order gets the stored answer and does not run twice. The agent sends progress acknowledgements
   during long steps, so a running step is not resent. A Hub restart no longer fails running work. This replaces the
   plain request/reply with 30 s, 20 min and 30 min waits.
2. **Primitives or whole actions.** Decided (Nick, at the start): the agent carries out whole actions such as
   `instance.create`, as Omega's `AGENTS.md` says. Orbit's one-primitive-per-resource rule (ADR 0271, N3) is dropped as the
   cause of Orbit's slow migration. Where a page lists small orders, they are steps inside one whole action unless the page
   says a step must stay separate. `AGENTS.md` stays as it is.

> **Superseded on implementation mechanics by [../architecture-charter.md](../architecture-charter.md) (2026-12-08).**
> Preserve the operations and HTTP/MCP contracts documented in these flow pages, but implement them natively per the Architectural Charter (Docker via `bollard`, Dockerized Reverb, container-side `/__orbit/vite`, pure netlink nftables + Rust `orbit-proxy`, `orbit-bus`, Caddy `admin.sock` JSON API + local `wake.sock` + Fleet Root CA, typed `incus`/`git` clients).

## Per-flow decisions

Original 2026-12-07 scope notes (operations & user-facing features to include per slice; implementation details overridden by [../architecture-charter.md](../architecture-charter.md) wherever they conflict):

| Flow | Question | Decided |
| --- | --- | --- |
| create-default | Phpactor index before the seed | Port as Orbit for PHP and Laravel; slice 4 with the Project import; adopted Instances keep their index |
| deploy-default | Automatic deploys | Manual `instance:deploy` first; Orbit's per-minute policy in slice 4 |
| deploy-default | Clones during a deploy | Keep Orbit's refusal (`instance.default_seed_in_flight`) |
| production | `instance:create` or `instance:clone` | As Orbit: `instance:clone` from a candidate, in the production slice |
| production | Upstream file and Omega's site render | Kept `upstream.caddy` as the switch's file (the Route render only imported it); since 2026-12-08 the switch replaces `<id>/upstream`, which the route dials as `{file.<path>}` through the Caddy admin socket |
| production | TLS for the production site | As Orbit's Route family |
| database | Server made by the role or by `database:server:create` | As Orbit: role installs Docker, the command runs the server |
| database | Where the server listens | Node's private address and the bridge gateway, container ACL rule on attach; replaces the proxy device |
| database, websocket | `.env` on attach | Written on add (built); stored keys stay the source |
| database | Credentials in orders | No plaintext: port Orbit's per-node sealing; no real credentials travel until then |
| websocket | Runtime reports | As Orbit |
| websocket | Reverb on the Instances' own node | 8443 accepts the bridge, guarded by the container ACL |
| websocket | Apply across nodes | In parallel, record each node's revision |
| roles | One action per role or orders per phase | One whole action per role; phases in progress and receipt; digest skip in slice 5 |
| roles | Pool on Beast | Hub names the parent dataset; agent creates dataset and pool when absent |
| roles | Caddy port on Beast | Role setting `caddy_http_port`; the old Orbit's Caddy forwards `*.omega` to it |

## Built code: the largest gaps

- Built: `instance.create` and dev default `instance.deploy` are whole resumable actions whose phases skip what already
  exists (container, checkout mark, `.git/orbit-deploy-steps/done` step records, seed); the seed writes
  `/etc/<prefix>/seed-manifest.json` and snapshots through `next-<commit>` renamed atomically to `seed-<commit>`, and
  clones during a deploy are refused with `instance.default_seed_in_flight`. Still missing: per-container NIC ACL
  limiting port 8080 to Caddy, hostname files before the first start, the Phpactor index (`php_index`), and automatic
  every-minute deploys for dev defaults (automatic deploys are built for production Instances).
- Built: production Instances (`instance:clone`, release `instance:deploy` with `before_activation` and
  `after_activation` steps and branch-head resolution, `env:sync`, `instance:rollback`, readback, automatic every-minute
  deploys, and production attachments) in release containers; see [production.md](production.md#built-code-compared) for
  remaining differences (preparation stops rather than freezing into swap; parallel capacity reservations and Schedules
  handover are not built).
- Built: orders signed by the Hub for one node, on a bus that keeps nothing and lets in only certified nodes.
- Built: `node.converge` with digest comparison against the state each node reports, parallel per-node dispatch, and startup
  resume from the Operation's plan step. The agent converges each selected role within the node action.
- Built: signed orders with stable IDs, the agent's results journal, phase progress, and startup resume for the durable
  Operation kinds.
- Built: the Hub tells websocket nodes when an app changed. The agent asks for all apps and writes them to Reverb's mounted registry file.
