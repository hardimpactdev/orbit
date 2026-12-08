# Mailpit for development Instances: contract

Decided 2026-12-07: Mailpit is on by default for development Instances. One Mailpit per app-dev node, a mail path in every development Instance container, and a Project setting that points the stock `.env` mailer at it. `instance:mailpit:setup` replaces Orbit's `instance:mail:update`.

The agent side is built (`crates/agent`). The Gateway side below is the contract for the laravel-rust Gateway; nothing in `crates/gateway` changed.

## Node: the app-dev role

`role.add app-dev` (and its converge) installs Mailpit after the Instance container host:

- Release Tool `mailpit` at the pin in `roles/pins.rs` (1.34.1, upstream `mailpit-linux-amd64.tar.gz`), through `tools::release` with the role as owner: `/opt/<prefix>/tools/mailpit/<version>-<run>`, linked at `/opt/<prefix>/tools/bin/mailpit`.
- User `<prefix>-mailpit`, data `/var/lib/<prefix>/mailpit`, unit `<prefix>-mailpit.service` (`node/systemd/mailpit.service`).
- `/etc/<prefix>/mailpit.env`, written from the bridge's address when the role runs: `MP_SMTP_BIND_ADDR=<bridge address>:<ORBIT_MAILPIT_SMTP_PORT>`, `MP_UI_BIND_ADDR=127.0.0.1:<ORBIT_MAILPIT_UI_PORT>`, any SMTP login accepted. A change restarts the unit.
- Containers reach SMTP through the guard ACL (`roles/access.rs`), which opens every node TCP port but PostgreSQL's and Reverb's; Mailpit's port must not be one of those.
- With ufw active, rule `<bridge>-mail`: `allow in on <bridge> to <bridge address> port <smtp> proto tcp`. The container host's removal deletes it with the bridge.
- `role.remove app-dev` removes the unit, settings, Tool and data before the container host.

Agent settings: `ORBIT_MAILPIT_SMTP_PORT` (default `1025`), `ORBIT_MAILPIT_UI_PORT` (default `8025`). On Sabre, Shark and Beast, which run the old Orbit's own Mailpit, set both to free ports (for example `1125` and `8125`).

## Gateway: what it records and sends

### The web UI Route

The Gateway records one private Route per app-dev node for Mailpit's UI, for example `mailpit.<node>.omega` (plain Orbit: `mailpit.<node>.orbit`), and sends it in `route.caddy_converge` as an ordinary site. No new agent rendering is needed:

```json
{"id": 31, "domain": "mailpit.beast.omega", "publication": "private", "upstream": "127.0.0.1:8125", "tls": "internal"}
```

The Gateway reads the UI port from the node's settings (the same value as the agent's `ORBIT_MAILPIT_UI_PORT`). It creates the Route when the node gets app-dev and destroys it when app-dev goes.

### The Project setting

Projects get `mail`: `mailpit` (default) or `project`.

- `mailpit`: Instance setup changes the exact stock line `MAIL_MAILER=log` (bare, `"log"` or `'log'`) to `smtp`. Nothing else changes; Laravel's stock `MAIL_HOST=127.0.0.1` and `MAIL_PORT=2525` already reach the proxy.
- `project`: `.env`'s mailer lines stay as the Project wrote them. The proxies are still installed.

Either way Orbit never overwrites a mailer the Project set itself.

### `instance.create`

Takes a new optional param `mail` (`"mailpit"` or `"project"`; missing means `mailpit`). Its `mail` phase runs after `environment` and before the setup steps, so a setup step that sends mail reaches Mailpit. Like the `environment` phase it converges on every run, so a resent order repeats it safely. The answer gains `mail` and `phases.mail`:

```json
{"mail": {"proxy": {"status": "applied", "units": ["orbit-mail-1025.socket", "..."]},
          "mailer": {"status": "changed", "lines": [50]}}}
```

### `instance:mailpit:setup` → `instance.mailpit_setup`

`POST /api/v1/instances/{instance}/mailpit/setup` starts an Operation of kind `instance.mailpit_setup` on the Instance's node. It is for running development container Instances; the Gateway refuses others with `instance.host_unavailable` (not app-dev or no container) or `instance.lifecycle_busy`. It holds the Instance's lock.

Params:

| Field | Value |
| --- | --- |
| `instance_id` | The Instance. |
| `application` | The application folder inside `/srv/workspace`, which holds `.env`. |
| `mail` | The Project's `mail` setting. Required. |

Answer:

| Field | Meaning |
| --- | --- |
| `mailpit` | `{unit, state}`: `running`, or `started` when the action started a stopped Mailpit. |
| `proxy` | `{status, units}`: `applied` (units written or sockets enabled), `unchanged`, or `skipped` with `reason` `mail_unit_conflict` (a unit Orbit did not write) or `mail_port_in_use` (another program holds 1025 or 2525). `units` lists the units it wrote. |
| `mailer` | `{status, lines?, guard_line?}`: `changed`, `already_smtp`, `not_present`, `left_as_written`, or `left_to_project`; `null` when the proxy was skipped. Line numbers only, never a value. |
| `restarted` | Units restarted after `.env` changed. |

Errors: `process.target_inactive` (container stopped: the action does not start it, or the sockets do not listen), `instance.host_unavailable` (no Mailpit unit on the node, or no `systemd-socket-proxyd` in the container), `instance.mail_unreachable` (a proxy does not get an SMTP greeting within 20 s), `env.configuration_invalid` (`.env` could not be read or written).

It is idempotent: a second run on a healthy Instance answers `running`, `unchanged`, `already_smtp` (or `left_to_project`) and restarts nothing.

## Old → new

| Old Orbit (hardimpactdev/orbit `main`) | Omega |
| --- | --- |
| `apps/gateway/config/instances.php` `mailpit` (`process`, `port`) | `ORBIT_MAILPIT_SMTP_PORT`, `ORBIT_MAILPIT_UI_PORT`; Mailpit is the app-dev role's, not a node Docker Process |
| `apps/gateway/app/Domain/Instances/DevelopmentMail.php` (`endpoint`, `units`) | `agent/src/executor/instance/mail.rs` (`units`); the endpoint is the bridge address the agent reads |
| `apps/gateway/app/Domain/Instances/Environment/DevelopmentMailUpdate.php` (`instance.mail_update`) | `instance.mailpit_setup` (`instance/mod.rs` `mailpit_setup`); the Gateway admission above |
| `swamp/ansible/instance_mail.py` (`guest inspect`/`install`, `socket_actions`, `linked`, activation record) | `instance/mail.rs` `proxy`, `ready`, `names_unit`, `port_in_use`, `{state}/mail/<id>/activation.json` |
| `swamp/ansible/instance_mail_line.py`, `tasks/instance-mail-line.yml` | `instance/mail.rs` `mailer_line`, `prefix_guard_line`, `apply_mailer` |
| `swamp/ansible/instance-mail-update.yml`, `tasks/instance-mail.yml` | `instance.mailpit_setup` |
| Refresh after the line changed (`config:clear`, `try-restart` web and queue units) | `attach::refresh`, shared with `instance.connection_environment` |
| `apps/gateway-rust/src/families/instance/mail_update.rs` on `feat/gateway-rust-migration` (`e3644ad`): `owned_fragment`, the link check, `listeners_available` | `instance/mail.rs` `owned_fragment`, `enablement`, `port_in_use`: a unit with a drop-in or another fragment, or an enablement entry Orbit did not make, is `mail_unit_conflict` |
| `apps/gateway-rust/src/families/instance/mail_update/{admit,refresh}.rs` | the Gateway admission above, and `attach::refresh` |
| `docs/reference/development-containers.md#development-mail` | `docs/concepts/projects-and-instances.mdx#development-mail` |

## Changed from Orbit

- A running `<prefix>-mail-<port>.service` counts as Orbit's own listener. Once a connection starts it, it holds the port even after its socket stops; Orbit's `mail_port_in_use` check refused that, so a stopped socket could never be repaired.
- A socket that changed, is not enabled or does not listen gets its proxy service stopped before it starts again, and a changed socket restarts (Orbit restarted only services, so a changed socket kept its old listener).
- Mailpit accepts any SMTP login, so a Project with placeholder credentials still delivers.
- A unit drop-in counts as a conflict only when it is the unit's own (`<unit>.d/`). The branch refused any drop-in, but Incus gives every service in a container the type-wide `/run/systemd/system/service.d/zzz-lxc-service.conf`, so that rule would skip every Instance after its first setup. A type-wide drop-in that moves a socket's address still fails the listen check.

## Proven

Unit tests: `instance/mail.rs` (units, socket rows, links, conflicts, the line rule with the cases of Orbit's `swamp/tests/ansible_instance_mail_line_test.py`), `roles/mailpit.rs`, `roles/check.rs` (release drift), `roles/app_dev.rs`, `instance/phases.rs` (the `mail` phase order), `machine.rs` and `proto`.

Live, Beast (throwaway Ubuntu 26.04 container on `mvrbr0`, nesting, ufw active, NATS JetStream, laravel/laravel): `role.add app-dev` installed Mailpit (SMTP `10.253.0.1:1025`, UI `127.0.0.1:8025`, ufw `orbitinst0-mail`), a second run changed nothing, the UI Route served Mailpit over HTTPS. The whole `instance.create` ran phase `mail` before the setup steps, changed the stock line, and a setup step's `Mail::raw` with the stock `.env` arrived in Mailpit during the create. `instance.mailpit_setup` repaired a stopped Mailpit, a wrong proxy target, a disabled socket held by its running proxy service, and the line; left `MAIL_MAILER=ses`; honoured `mail: project`; skipped a foreign unit; refused a stopped container. `instance.destroy` removed the mail record.

Live, Sabre (fan-out clone `omega-s5-mailpit`, runtime built in Shark clone `omega-s5-mailpit-build` and relayed; a fresh inner node `mailpit-node` with the agent, sealed orders from the inner Gateway's NATS user): the same role, Route and repair cases, plus Orbit's cases `foreign-v4-port` (`mail_port_in_use`), `socket-listen-drift` with a unit drop-in (`mail_unit_conflict`), and raw SMTP through both `127.0.0.1:2525` and `127.0.0.1:1025` in the container landing in Mailpit. The lab egress is proxy-only, so it needed lab-only settings (Incus without AppArmor, a dnsmasq catch-all on the lab bridge, `.curlrc` and Incus proxies) and the Laravel create could not fetch from GitHub there (`orbit-git` runs with a cleared environment).

Orbit's `swamp/proof/instance/mail-update.cases.yaml`: covered live are `smtp-and-edit`, `already-smtp-replay`, `foreign-mail-unit`, `foreign-v4-port`, `socket-listen-drift`, `dnat-drift` (as a wrong proxy target), `stopped`; by unit tests `missing-mailer`, `ambiguous-mailer`, `crlf-mailer`, `foreign-env-link`, `missing-proxy` (error path). Gateway-side cases (`missing-instance`, `invalid-key`, `lifecycle-busy`, `busy`, `access`, `timed-out`, `cancelled`, `production`, `checkout`, `missing-endpoint`, `reserved-port`) belong to the `instance:mailpit:setup` endpoint. Not ported: `legacy-app-account`, `nested-app-memberships`, `interrupted-refresh*` (Orbit's durable refresh obligation; Omega re-runs the whole action), `foreign-v6-port`, `monorepo` root `.env` (the Gateway sends `application`), `oversized-dotenv`.

## Flow (from Orbit's `docs/cli/instance/mail-update.mmd`)

```mermaid
sequenceDiagram
  participant C as Caller
  participant G as Gateway
  participant N as app-dev node agent
  C->>G: instance:mailpit:setup (HTTP or MCP)
  alt admission refused
    G-->>C: Error with request ID
  else admitted
    G-->>C: 202 Operation
    G->>N: instance.mailpit_setup (sealed order)
    N->>N: Mailpit unit running (start it if stopped)
    N->>N: Read mail units, links, listeners
    alt unit or port held by something else
      N-->>G: proxy skipped (mail_unit_conflict or mail_port_in_use)
    else path ready
      N->>N: Record units to activate, write units, reload, restart, enable or start sockets
      N->>N: Check both proxies answer with an SMTP greeting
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

- The bridge and NIC ACL rules and the bridge helper call (`instance_bridge.py`) for the Mailpit address: Omega's containers have no ACLs. The node's ufw rule replaces them.
- The `started` exception for a copy whose systemd does not answer yet: `instance.create` waits for systemd before it sets up mail.
- The staged `.env` publication that kept ACLs and xattrs: the file is written through Incus with its owner and mode, as `instance.connection_environment` writes it.
- `config:clear` as `www-data` and the app-account move: the shared refresh removes `bootstrap/cache/config.php` and try-restarts the active `<prefix>-*.service` units.
- The `instance:migrate` mail phase (`mail-result.json`): Omega has no migrate.
- From `feat/gateway-rust-migration`: the receipt-plan form (one primitive per step, etags, `from_revision`), the container ACL rule (`incus.acl.ensure` with "Orbit development SMTP") and the bridge endpoint step, and the seed manifest's mail-socket links (`apps/agent/crates/instance`). Omega runs the whole action in the agent, has the guard ACL, and takes no seed manifest.
- Old Orbit had no Mailpit installer (an operator made the `mailpit` Docker Process), so the role's install is new.
