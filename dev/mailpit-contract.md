# Mailpit for development Instances: contract

Decided 2026-12-07: Mailpit is on by default for development Instances: a mail path in every development Instance container, and a Project setting that points the stock `.env` mailer at it. `instance:mailpit:setup` replaces Orbit's `instance:mail:update`.

Decided 2026-12-23: the whole development fleet has one Mailpit, on the node that holds `mail-dev`, with its UI at `https://mailpit.<suffix>`. It replaces the Mailpit each `app-dev` node ran before.

## The holder: the `mail-dev` role

`mail-dev` is a singleton role that may share a node with any role. `role.add mail-dev` installs Caddy and:

- Release Tool `mailpit` at the pin in `roles/pins.rs` (upstream `mailpit-linux-amd64.tar.gz`), through `tools::release` with the role as owner: `/opt/<prefix>/tools/mailpit/<version>-<run>`, linked at `/opt/<prefix>/tools/bin/mailpit`.
- User `<prefix>-mail-dev`, data `/var/lib/<prefix>/mail-dev`, unit `<prefix>-mail-dev.service` (`crates/agent/assets/systemd/mailpit.service`).
- `/etc/<prefix>/mail-dev.env`, written from the node's WireGuard address when the role runs: `MP_SMTP_BIND_ADDR=<WireGuard address>:1025`, `MP_UI_BIND_ADDR=127.0.0.2:8026`, any SMTP login accepted. A change restarts the unit. A wildcard, loopback or public address is refused, never bound.

These names and ports are not those of a node's own Mailpit from before the fleet one (`<prefix>-mailpit.service`, `/etc/<prefix>/mailpit.env`, `/var/lib/<prefix>/mailpit`, UI on `127.0.0.1` at any port its node was given). The fleet's UI has a loopback address of its own, so the two never share a socket, also when the node's UI is on 8026. Both run side by side on a holder that is `app-dev` too, until it switched. They share only the Tool, which stays while either runs.

The install ends only when SMTP greets on that address and the UI answers, so an `active` role is a healthy holder. The ports are fixed: the settings `mailpit_smtp_port` and `mailpit_ui_port` are gone. `mail-dev` opens no WAN port, so a node whose only web role it is serves private Routes only: a public Route is refused there (`route.executor_unavailable`), and so is removing the last other web role while public Routes remain (`node.has_routes`). The Hub protects `mailpit-smtp` (1025) and `mailpit-ui` (8026) on the holder against operator deny rules.

The Hub publishes one private Route for the UI. `routes.fleet_mailpit` marks it as the role's, apart from a node's own Mailpit Route whatever its name or port. It is otherwise an ordinary private Route of its node: in a Cluster it is one of the Cluster's names, so the Router proxies it on port 443, a mode change proves it, and an active Cluster needs a Router for it. Its exact DNS record wins over any wildcard, imported answer or other Cluster's answer for the suffix:

| The holder | `mailpit.<suffix>` answers | The holder's Caddy admits |
| --- | --- | --- |
| Outside an active Cluster | The holder's WireGuard address | `clients` |
| In an active Cluster in Router mode | The Router's WireGuard address | The Router's connections (`member_sources`), with a visitor from `clients` |
| The Cluster's Router itself | Its own WireGuard address | `clients` |
| In a Cluster in direct mode | The holder's WireGuard address, once `cluster:mode:set` proved the name | The proved direct clients, which are the fleet's WireGuard network |
| In an active Cluster that does not answer for it, such as a Route published in direct mode | Nothing: the name is withheld (NODATA), also from a suffix that points at the unproved member | `clients` |

Publishing takes the Cluster's lock, then the node's send lock. It converges the holder's Caddy, commits the Route, and refreshes the Router and DNS (`RouteChanges`). Every withdrawal, also of a node's own `mailpit.<node>.<suffix>`, sets the Route `removing`, converges the node's Caddy, refreshes the Router and DNS, and only then deletes the Route. In direct mode the refresh retires the name's proof instead, so a holder that returns needs a new one. When the role took Caddy with it, only the Router or proof and DNS are refreshed. A failed withdrawal leaves the Route `removing`, which nothing publishes, and a retry finishes it. A converge of the holder publishes again until its Router answers for the name and the `dns` holder has applied the zone.

A holder without a Cluster rule refuses the Router over the LAN, because it cannot tell the Router's visitors apart. So the holder gets its rule before DNS names the Router:

- **Another member's change** first gives the rule to a holder the Cluster does not answer for yet, such as one from before the Cluster routed Mailpit. If the holder does not take it, the change goes on without the name, and the holder's own converge publishes it.
- **Activating, deactivating, joining and leaving** open both paths before DNS moves and until cached answers expired: the holder trusts the Router and still admits direct WireGuard visitors. Its other sites stay open meanwhile, as other members' are.
- **The holder's firewall** admits the Router's LAN address on Caddy's ports before the Router's readiness probe, in each of these changes and when the Route is published, because `mail-dev` opens no port itself. A holder that refuses stops the change before DNS moves.
- **Leaving** ends with the node dropping the Cluster's configuration and firewall rule, whatever the Router answers. If the node does not take it, `cluster_departures` keeps the departure on record: the node's next Route change or converge, or a Hub restart, finishes it. No new site is published over the old rule. While the change still runs, a converge of the node or its sites leaves the rule alone, and the firewall keeps admitting the Router until the departure ends.
- **Replacing the Router** has the holder trust both Routers until cached answers expired, also when it is one of them.

```json
{"id": 31, "domain": "mailpit.orbit", "publication": "private", "upstream": "http://127.0.0.2:8026",
 "clients": ["<ORBIT_WIREGUARD_CIDR>"]}
```

`mailpit.<suffix>` is a reserved domain.

`clients` is the boundary of the inbox: Caddy refuses every visitor whose address is outside the fleet's WireGuard network. The Hub always sends it. A Cluster rule narrows which connections may bring such a visitor and never widens it. That matters for a Router too, since it also admits visitors from members' earlier LAN addresses until a LAN change is finished. The boundary matters because other roles on the holder (`websocket`, `ingress`, an app role) open Caddy's ports to every network. The check is on the visitor's address as Caddy resolves it: the connection's own for a direct client on any port, or the one the Cluster Router or a trusted front web server on the same host forwarded, read from the right so a visitor cannot claim another. A front server that forwards no visitor address gets no answer. The Router's own host is admitted by the WireGuard address the Router forwards for it.

On a holder with a non-default `caddy_http_port`, a front web proxy on the same host reaches the Route over Caddy's loopback HTTP site, like every private Route there.

`role.remove mail-dev` removes the unit, settings, Tool and mail, and the Hub withdraws the Route.

## The target

The Hub sends `mail_target`, `{"address": "<holder's WireGuard address>", "port": 1025}`, with `role.add app-dev`, an explicit `node.converge` that includes `app-dev`, `instance.create` and `instance.mailpit_setup`. It sends none while no node holds `mail-dev` `active`. The converge an Instance triggers for a missing PHP or Bun minor never names a target, and `role.add app-dev` ignores it on a node that still runs its own Mailpit: only an explicit converge switches such a node, because it also withdraws the old Route and ports. A nested fleet has its own Hub and so only its own holder.

The agent keeps its state in `/var/lib/<prefix>/agent/mail-target.json` (`roles/mailpit.rs` `Files`):

- `target`: the fleet Mailpit this node's containers proved to reach. It stays when the holder goes.
- `next`: the holder a switch, a create or a repair is trying. The guard ACL opens it, and only containers that proved it themselves use it.
- `settled`: no work is outstanding.

Three things read it:

- **The guard ACL** (`roles/access.rs`) opens exactly `<address>/32` on that port to development containers, and during a switch the old and the new one. On a host whose own active `ufw` refuses forwarding, Orbit's coexistence rules let the bridge out on the WireGuard interface. A production guard ACL opens the egress proxy only.
- **Rebinds**: a wake, a transfer's import and a boot write `target` into the mail proxies, never one the container brought from another node. A container that already moved to `next` keeps it while others are pending. On a settled node, a container without proxies gets both once it woke or was imported: it was made without a holder and slept through the switch. It has to reach the target itself first, since the node may still count as settled on a holder that is gone. A unit or port that is not Orbit's stays, and so does `.env`. A wake does this before it releases the visits it held, so a first request that sends mail finds the new Mailpit. If systemd refuses the change, the container's activation record stays and the node is no longer settled: the next wake or ordinary converge finishes it.
- **The node state**: `development_mail` names `target` only while `settled`, so the Hub converges `app-dev` whenever work is outstanding.

## Cutover

Mail never has nowhere to go. Installing the holder switches nothing, also on a node that runs its own Mailpit. While no healthy holder exists, an `app-dev` node keeps the Mailpit it already runs, and every proxy keeps its target. The agent reads that Mailpit's address and port from its own `/etc/<prefix>/mailpit.env`, so a node that ran it on 1125 keeps 1125. A new `app-dev` node never gets one.

Once a converge of `app-dev` carries a target (`instance/mail_target.rs` `switch`):

1. The agent checks that the target greets. If not, nothing changes (`waiting`).
2. It stores the target as `next`, and the guard ACL opens it beside the old one.
3. Each running container connects to the target itself. Only when that greets do its proxies move, and both must greet afterwards; otherwise they go back. A container that does not reach the target keeps its working path: the node reaching the holder proves nothing about the way through the bridge.
4. If a container could not move, such as a busy one, the switch stops here (`pending`, with `problems`). The node's own Mailpit stays, wakes and imports keep using it, and the next converge continues.
5. The target becomes the one rebinds use, and a container that woke since its turn moves too; one that cannot is `pending`, as above. The node's own Mailpit goes, with the mail it held; the fleet's on the same node stays.
6. The guard ACL keeps only the new target, and the node is settled (`switched`). Sleeping containers move, or get their proxies, when they wake. A wake that cannot do it, or cannot even read the container, still releases its visits; the node is then no longer settled, so the next ordinary converge finishes it.
7. The Hub withdraws `mailpit.<node>.<suffix>` and drops the stored Mailpit ports. A Route or port left behind by an interrupted converge goes with the next one.

A repeated converge changes nothing (`unchanged`). `full` checks every container again.

- **Holder reassigned** (`node:role:remove`, then `node:role:add` on another node): the target differs, so the next converge switches again.
- **Holder removed**: existing proxies keep their last target. A new Instance is skipped with `no_fleet_mailpit` and its `.env` stays as written. The node is then no longer settled, so when a holder is back, at the same address too, an ordinary converge gives that Instance its proxies.
- **A create or repair after the holder changed, before the converge**: the Instance tries the new holder itself. If it greets, that Instance uses it, and the node's target waits for the converge. If not, nothing on the node or the Instance changes: a create reports the proxy skipped with `mail_unreachable` and leaves `.env` as written, `instance.mailpit_setup` fails with `instance.mail_unreachable`, and the next converge tries again.
- **A new Instance before its node switched** uses the node's own Mailpit and moves with the others.
- **An agent from before `mail-dev`** is not asked to switch. Until its node has switched, the Hub keeps passing the stored `mailpit_smtp_port` and `mailpit_ui_port` on, so such an agent never moves its Mailpit away from its containers. The ports are not part of the settings digest, are not shown, and cannot be set. An agent that knows `mail-dev` never writes them to its `role-settings.json`.

## Hub: what it records and sends

### The Project setting

Projects get `mail`: `mailpit` (default) or `project`.

- `mailpit`: Instance setup changes the exact stock line `MAIL_MAILER=log` (bare, `"log"` or `'log'`) to `smtp`. Nothing else changes; Laravel's stock `MAIL_HOST=127.0.0.1` and `MAIL_PORT=2525` already reach the proxy.
- `project`: `.env`'s mailer lines stay as the Project wrote them. The proxies are still installed.

Either way Orbit never overwrites a mailer the Project set itself.

### `instance.create`

Takes the optional params `mail` (`"mailpit"` or `"project"`; missing means `mailpit`) and `mail_target`. Only its `mail` phase decides the mail path: starting the new container never installs proxies from the node's stored target, and a copy loses the proxies in its default's seed before its first boot, so they never listen for a holder that is gone. Units under those names that are not Orbit's stay. The phase runs after `environment` and before the setup steps, so a setup step that sends mail reaches Mailpit. Like the `environment` phase it converges on every run, so a resent order repeats it safely. The answer gains `mail` and `phases.mail`:

```json
{"mail": {"proxy": {"status": "applied", "units": ["orbit-mail-1025.socket", "..."]},
          "mailer": {"status": "changed", "lines": [50]}}}
```

### `instance:mailpit:setup` → `instance.mailpit_setup`

`POST /api/v1/instances/{instance}/mailpit/setup` starts an Operation of kind `instance.mailpit_setup` on the Instance's node. It is for running development container Instances; the Hub refuses others with `instance.host_unavailable` (not app-dev or no container) or `instance.lifecycle_busy`. It holds the Instance's lock.

Params:

| Field | Value |
| --- | --- |
| `instance_id` | The Instance. |
| `application` | The application folder inside `/srv/workspace`, which holds `.env`. |
| `mail` | The Project's `mail` setting. Required. |
| `mail_target` | The holder's SMTP listener. Absent or null without one. |

Answer:

| Field | Meaning |
| --- | --- |
| `mailpit` | The target used, `{address, port}`; `null` without one. On a node that still runs its own Mailpit also `{unit, state}`: `running`, or `started` when the action started it. |
| `proxy` | `{status, units}`: `applied` (units written or sockets enabled), `unchanged`, or `skipped` with `reason` `no_fleet_mailpit` (no Mailpit to use; `.env` stays as written), `mail_unreachable` (`instance.create` only: the holder or the new proxies do not greet; no socket stays open and `.env` stays as written), `mail_unit_conflict` (a unit Orbit did not write) or `mail_port_in_use` (another program holds 1025 or 2525). `units` lists the units it wrote. |
| `mailer` | `{status, lines?, guard_line?}`: `changed`, `already_smtp`, `not_present`, `left_as_written`, or `left_to_project`; `null` when the proxy was skipped. Line numbers only, never a value. |
| `restarted` | Units restarted after `.env` changed. |

Errors: `process.target_inactive` (container stopped: the action does not start it, or the sockets do not listen), `instance.host_unavailable` (no container, or no `systemd-socket-proxyd` in it), `instance.mail_unreachable` (the container does not reach the holder, or a proxy gets no SMTP greeting within 20 s; the mail path is left, or put back, as it was: proxies return to their target, and a first installation takes its sockets and units away again), `env.configuration_invalid` (`.env` could not be read or written).

A first installation is on record at the node (`{state}/mail/<id>/first.json`) until both proxies greeted. If its sockets cannot be closed after a failure, the action fails with that instead of `instance.mail_unreachable`, `instance.create` does too, and the next run closes or proves them. Units and boot links that were there before, or are not Orbit's, stay.

It is idempotent: a second run on a healthy Instance answers `unchanged`, `already_smtp` (or `left_to_project`) and restarts nothing.

## Old → new

| Old PHP Orbit | Rust Orbit |
| --- | --- |
| The old PHP Hub's `config/instances.php` `mailpit` (`process`, `port`) | Fixed ports 1025 and 8026; Mailpit is the `mail-dev` role's, not a node Docker Process |
| The old PHP Hub's `app/Domain/Instances/DevelopmentMail.php` (`endpoint`, `units`) | `agent/src/executor/instance/mail.rs` (`units`); the endpoint is the stored target (`instance/mail_target.rs`) |
| The old PHP Hub's `app/Domain/Instances/Environment/DevelopmentMailUpdate.php` (`instance.mail_update`) | `instance.mailpit_setup` (`instance/mod.rs` `mailpit_setup`); the Hub admission above |
| `instance_mail.py` (`guest inspect`/`install`, `socket_actions`, `linked`, activation record) | `instance/mail.rs` `proxy`, `ready`, `names_unit`, `port_in_use`, `{state}/mail/<id>/activation.json` |
| `instance_mail_line.py`, `tasks/instance-mail-line.yml` | `instance/mail.rs` `mailer_line`, `prefix_guard_line`, `apply_mailer` |
| `instance-mail-update.yml`, `tasks/instance-mail.yml` | `instance.mailpit_setup` |
| Refresh after the line changed (`config:clear`, `try-restart` web and queue units) | `attach::refresh`, shared with `instance.connection_environment` |
| The old Rust Hub's `src/families/instance/mail_update.rs` on the Rust migration branch (`e3644ad`): `owned_fragment`, the link check, `listeners_available` | `instance/mail.rs` `owned_fragment`, `enablement`, `port_in_use`: a unit with a drop-in or another fragment, or an enablement entry Orbit did not make, is `mail_unit_conflict` |
| The old Rust Hub's `src/families/instance/mail_update/{admit,refresh}.rs` | the Hub admission above, and `attach::refresh` |
| `docs/reference/development-containers.md#development-mail` | `docs/concepts/projects-and-instances.mdx#development-mail` |

## Changed from Orbit

- A running `<prefix>-mail-<port>.service` counts as Orbit's own listener. Once a connection starts it, it holds the port even after its socket stops; Orbit's `mail_port_in_use` check refused that, so a stopped socket could never be repaired.
- A socket that changed, is not enabled or does not listen gets its proxy service stopped before it starts again, and a changed socket restarts (Orbit restarted only services, so a changed socket kept its old listener).
- Mailpit accepts any SMTP login, so a Project with placeholder credentials still delivers.
- A unit drop-in counts as a conflict only when it is the unit's own (`<unit>.d/`). The branch refused any drop-in, but Incus gives every service in a container the type-wide `/run/systemd/system/service.d/zzz-lxc-service.conf`, so that rule would skip every Instance after its first setup. A type-wide drop-in that moves a socket's address still fails the listen check.

## Proven

The fleet Mailpit has unit tests: `roles/mailpit.rs` (binding, the stored target), `instance/mail_target.rs` (order, busy containers, reassignment, no holder), `roles/access.rs` (both guards), `instance/rebind.rs`, `crates/caddy/src/build/tests.rs` (who the holder's Caddy admits), and on the Hub `resource_tests/mailpit.rs` (Route, cutover, repeat), `resource_tests/clusters.rs` (Router, direct mode, withdrawal) and `vpn_zone.rs` (the DNS record). Its live proof is `proofs/instance/runtime.test.ts`. The live results below are from the per-node Mailpit.

Unit tests: `instance/mail.rs` (units, socket rows, links, conflicts, the original mailer-line regression cases), `roles/mailpit.rs`, `roles/check.rs` (release drift), `roles/app_dev.rs`, `instance/phases.rs` (the `mail` phase order), `machine.rs` and `proto`.

Live, Beast (throwaway Ubuntu 26.04 container on `mvrbr0`, nesting, ufw active, NATS JetStream, laravel/laravel): `role.add app-dev` installed Mailpit (SMTP `10.253.0.1:1025`, UI `127.0.0.1:8025`, ufw `orbitinst0-mail`), a second run changed nothing, the UI Route served Mailpit over HTTPS. The whole `instance.create` ran phase `mail` before the setup steps, changed the stock line, and a setup step's `Mail::raw` with the stock `.env` arrived in Mailpit during the create. `instance.mailpit_setup` repaired a stopped Mailpit, a wrong proxy target, a disabled socket held by its running proxy service, and the line; left `MAIL_MAILER=ses`; honoured `mail: project`; skipped a foreign unit; refused a stopped container. `instance.destroy` removed the mail record.

Live, Sabre (a fan-out clone, runtime built in a Shark clone and relayed; a fresh inner node `mailpit-node` with the agent, sealed orders from the inner Hub's NATS user): the same role, Route and repair cases, plus Orbit's cases `foreign-v4-port` (`mail_port_in_use`), `socket-listen-drift` with a unit drop-in (`mail_unit_conflict`), and raw SMTP through both `127.0.0.1:2525` and `127.0.0.1:1025` in the container landing in Mailpit. The lab egress is proxy-only, so it needed lab-only settings (Incus without AppArmor, a dnsmasq catch-all on the lab bridge, `.curlrc` and Incus proxies) and the Laravel create could not fetch from GitHub there (`orbit-git` runs with a cleared environment).

From the original mail-update proof cases, live checks cover `smtp-and-edit`, `already-smtp-replay`, `foreign-mail-unit`, `foreign-v4-port`, `socket-listen-drift`, `dnat-drift` (as a wrong proxy target), `stopped`. Unit tests cover `missing-mailer`, `ambiguous-mailer`, `crlf-mailer`, `foreign-env-link`, `missing-proxy` (error path). Hub-side cases (`missing-instance`, `invalid-key`, `lifecycle-busy`, `busy`, `access`, `timed-out`, `cancelled`, `production`, `checkout`, `missing-endpoint`, `reserved-port`) belong to the `instance:mailpit:setup` endpoint. Not ported: `legacy-app-account`, `nested-app-memberships`, `interrupted-refresh*` (the old PHP Orbit's durable refresh obligation; Orbit re-runs the whole action), `foreign-v6-port`, `monorepo` root `.env` (the Hub sends `application`), `oversized-dotenv`.

## Flow (from Orbit's `docs/cli/instance/mail-update.mmd`)

```mermaid
sequenceDiagram
  participant C as Caller
  participant G as Hub
  participant N as app-dev node agent
  participant M as mail-dev node
  C->>G: instance:mailpit:setup (HTTP or MCP)
  alt admission refused
    G-->>C: Error with request ID
  else admitted
    G-->>C: 202 Operation
    G->>N: instance.mailpit_setup (sealed order)
    N->>N: Pick the target: the holder, or the node's own Mailpit before the switch
    N->>N: Read mail units, links, listeners
    alt no Mailpit to use
      N-->>G: proxy skipped (no_fleet_mailpit), .env as written
    else unit or port held by something else
      N-->>G: proxy skipped (mail_unit_conflict or mail_port_in_use)
    else path ready
      N->>N: Record units to activate, write units, reload, restart, enable or start sockets
      N->>M: Check both proxies answer with an SMTP greeting
      alt mail: mailpit and the exact stock line
        N->>N: MAIL_MAILER=log becomes smtp; clear cached config, restart running units
      else already smtp, own mailer or mail: project
        N->>N: .env left as it is
      end
      N-->>G: Receipt: mailpit, proxy, mailer, restarted (no values)
    end
    G-->>C: Operation result
  end
```

## Left out

- The `started` exception for a copy whose systemd does not answer yet: `instance.create` waits for systemd before it sets up mail.
- The staged `.env` publication that kept ACLs and xattrs: the file is written through Incus with its owner and mode, as `instance.connection_environment` writes it.
- `config:clear` as `www-data` and the app-account move: the shared refresh removes `bootstrap/cache/config.php` and try-restarts the active `<prefix>-*.service` units.
- The `instance:migrate` mail phase (`mail-result.json`): Orbit has no migrate.
- From the Rust migration branch: the receipt-plan form (one primitive per step, etags, `from_revision`), the container ACL rule (`incus.acl.ensure` with "Orbit development SMTP") and the bridge endpoint step, and the seed manifest's mail-socket links (`apps/agent/crates/instance`). Orbit runs the whole action in the agent, has the guard ACL, and takes no seed manifest.
- Old Orbit had no Mailpit installer (an operator made the `mailpit` Docker Process), so the role's install is new.
