# Stock PHP node role baselines

From the Orbit checkout on `mig-node-tool`, run `./run-live.sh role_add`, `./run-live.sh role_converge`, or `./run-live.sh role_remove` from this directory. The script prints sanitized evidence after Swamp verifies fixture cleanup and the caller verifies removal of the private Swamp repository.

Each run exports the chart's pinned Gateway source and copies dependencies from the nested Gateway after comparing Composer locks. Swamp runs as `orbit` using the provisioned API key file. The stock PHP server runs inside private user, network and PID namespaces with fresh SQLite, application storage and credentials. Only loopback is available. PHP's ordinary HTTP routes, peer identity middleware, directed grants and idempotency run against fixture records. The loopback caller stands in for transport from a WireGuard peer. This exercises the record-only agent branch with real persisted changes and covers neither WireGuard transport nor host-bearing role branches.

Swamp checks the HTTP receipt against an independent database observation, repeats the keyed request and checks that no additional state changed. The fixture checks the neighboring agent assignment and setting and reports the observed job, engine-step and product Swamp run counts. A private PID namespace shuts down its processes when its init exits. The final Swamp job verifies deletion of the fixture, and the launcher removes the private repository on exit.

## PHP/Rust pairs

On the same Instance, append `pair` to any of the three commands above. The launcher
builds the committed Rust candidate, stages it alongside the pinned PHP source,
and runs the operation's `pair.yaml`. Each leg starts with a fresh migrated
database and a fresh private namespace. The candidate HTTP listener is enabled
locally with `SPIKE_NODE_ROLES=1`.

The pair compares public receipt fields apart from wall-clock timestamps,
stored fingerprints, replay and conflicting-key behavior, assignment and client
settings, and the absence of queued or engine work. Both runtimes are queried
over loopback. For role add and remove, the fixture also stages the shared notice migration and
PHP relay. It compares the complete NodeUpdated payload on the private orbit
channel and checks that keyed replay adds no notice. The fixture uses Laravel's
log broadcaster. Reverb and JetStream network delivery and public Gateway
routing remain outside this pair.

## Live notices

Run the record-only add and remove pairs with the Gateway's pinned NATS server. The launcher stages the broker and the installed Reverb distribution into each private Swamp repository on `nested-gateway`.

```bash
SPIKE_NATS_BIN=/absolute/path/to/nats-server ./run-live.sh role_add live
SPIKE_NATS_BIN=/absolute/path/to/nats-server ./run-live.sh role_remove live
```

Each leg starts a private JetStream store and Reverb server. A separate fixture Gateway identity authorizes the `private-orbit` subscription, and the role caller uses its directed grant to the target. The pair compares the complete envelope delivered to the WebSocket subscriber with the stored JetStream envelope. It checks the payload against PHP and checks that keyed replay adds no notice. The Swamp cleanup job retires the leg directories, and the launcher verifies removal of the repository.
