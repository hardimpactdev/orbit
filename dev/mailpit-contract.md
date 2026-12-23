# Fleet Mailpit for development Instances

Assign the singleton `mail-dev` role to `services` after deployment. Converge each `app-dev` Node once SMTP answers. Open [Mailpit](https://mailpit.orbit) from WireGuard. No Project attachment is needed.

## Listener and Route

The holder installs the pinned Mailpit release, its system user, database and `orbit-mailpit.service`. The Gateway supplies the Node's enrolled private IPv4 address from the configured WireGuard network. Missing or invalid addresses fail the install. SMTP binds that address on TCP 1025 and accepts placeholder credentials. The UI and API bind `127.0.0.1:8025`. The role protects both ports against deny rules.

The Gateway owns the exact private DNS answer and the private `mailpit.<suffix>` Route to `http://127.0.0.1:8025`. The ordinary managed Caddy projection uses the Node's configured ports, including HTTPS 9443 behind the services front server. Caddy requires the original client address to belong to the fleet WireGuard network. The front server must forward that address. Removing the role withdraws the Route and DNS answer and deletes the holder's Mailpit data.

## Cutover and recovery

1. Deploy the Gateway and agents. With no active holder answering SMTP, leave any per-Node Mailpit, its Route, current proxy units and guard grant in place. Obsolete port settings are discarded. The installed listener's own bind preserves a custom bridge port during cutover.
2. Add `mail-dev` once. The Gateway refuses assignment to an app-dev Node with a per-Node Mailpit Route, and the agent protects the local installation even if the Route is missing. Cut over that Node to another holder before assigning it `mail-dev`. The Gateway sends the active holder's `mailpit_target` as `{address, port}` on app-dev convergence, development container creation and mail setup. Only the current fleet's records count. A nested fleet without a holder skips mail.
3. The app-dev agent requires a 220 greeting. It saves the target and admits the holder's exact IPv4 /32 and SMTP port in the development guard. It keeps the previous grant during the switch. Production's guard stays proxy-only.
4. Retarget both loopback services in running containers and verify SMTP through both sockets. Update managed service files in stopped containers except nested containers, which rebind at boot. Frozen containers rebind existing managed services on resume even when SMTP is unavailable. Runtime preparation for create, deploy or transfer never retires Mailpit. A busy container, conflict or incomplete switch defers retirement. Repeat converge to finish.
5. Remove the per-Node service, tools and data, narrow the grant, then withdraw `mailpit.<node>.<suffix>` after the agent acknowledges the switch. **Messages stored in per-Node Mailpits are discarded.** A repeat converge with matching state needs no changes.
6. After reassignment converge app-dev again. Wake and transfer use the destination agent's stored target. Removing the holder leaves existing targets intact. Creation and repair without a healthy holder report `proxy.status=skipped`, `reason=no_fleet_mailpit` and leave the mailer as written.
7. If creation or repair skips the proxies during an outage, the agent records pending work separately from the saved target and guard. When the same holder returns, ordinary app-dev convergence installs and checks both proxies without editing `.env`. An incomplete pass keeps the work pending. After a successful pass the next converge is unchanged.

## Development containers

Orbit manages sockets on `127.0.0.1:1025` and `127.0.0.1:2525` and their systemd-socket-proxyd services. Creation runs the mail phase before Project steps. `POST /api/v1/instances/{instance}/mailpit/setup` repairs an awake development container and returns an Operation with `mailpit`, `proxy`, `mailer` and `restarted`. Foreign units and occupied ports report `mail_unit_conflict` and `mail_port_in_use`. A skipped proxy leaves the mailer alone.

With the default Project policy `mailpit`, only an unambiguous exact stock `MAIL_MAILER=log` line (bare or quoted) changes to `smtp`. The `project` policy keeps the file as written. Both policies use the same proxies. A changed mailer clears cached configuration and refreshes running units on repair.

## Deployment proof

On WireGuard, verify the HTTPS UI and query `/api/v1/messages` for distinct messages sent through both loopback ports from existing Instances on Sabre and Beast. Verify a client outside WireGuard cannot access the UI or API. Check that Beast, Sabre and Shark have neither a local unit nor a per-Node Route. Confirm a repeat converge leaves each Node unchanged.
