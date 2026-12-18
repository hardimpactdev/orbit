"""Steps for proving a production `instance:transfer` between two app-prod nodes.

The fan-out clone has one app-prod node, so none of these is built yet. Each is declared so its cases
validate, and `validate` refuses any case that uses one unless the case is `pending` and names it.
"""

import registry

registry.register(
    # Writes `marker` into the Instance's shared volume instance-<id>-shared (mounted at /srv/shared) on `on`
    # (default app-prod) in setup. In expect it reads the marker back on `on`, or with `absent: true` checks
    # that `on` no longer holds the volume or the Instance folder /var/lib/orbit/production/<id>/.
    'prod_shared_marker', None, ('setup', 'expect'), {'instance_id', 'marker'}, {'on', 'absent'},
    lock='global', names_node=True)
registry.register(
    # Starts a client loop on the gateway guest that requests `path` on `domain` through Caddy and follows the
    # Route from `source` to `destination` (it pins the domain to whichever node publishes it; give the same node
    # twice for a transfer that rolls back). Binds `${as}.tag`.
    'transfer_client_loop_start', None, ('act',), {'as', 'domain', 'source', 'destination'}, {'path', 'interval_ms'},
    lock='global', binds=lambda args: (f"{args['as']}.tag",))
registry.register(
    # Stops the loop and asserts client continuity: every reply is the live release's 200 or the drain's 503,
    # the 503s form one window no longer than `max_drain_seconds`, no connection error or other status occurs,
    # the replies before the window come from the source and those after it from the destination, and each
    # body in `expect_bodies` was seen on both sides of the window.
    'transfer_client_loop_stop', None, ('act', 'expect'), {'loop'}, {'max_drain_seconds', 'expect_bodies'},
    lock='global')
registry.register(
    # Reads the effect log the Schedule and Process append to under /srv/shared (`<unit> <unix time>`), places
    # each line on a node by the Operation's drain and cutover times, and reads the systemd state on each of
    # `nodes`. Asserts the single job effect: each Schedule tick ran exactly once
    # on one node (no tick on two nodes, none lost outside the drain window), the Process never ran on two nodes
    # at once, and at the end only `ends_on` runs the Process and has the Schedule timer enabled.
    'prod_job_effect', None, ('expect',), {'instance_id', 'nodes', 'ends_on'}, {'schedule', 'process'},
    lock='global')
registry.register(
    # Makes the next production transfer fail at `at` (`export` on the source, `import` or `readiness` on the
    # destination) and undoes it when the case ends. With `restart_gateway: rollback`, also restarts the
    # Gateway once the Operation records its first rollback step, so the resumed job finishes the rollback.
    'transfer_fault', None, ('setup', 'act'), {'on', 'at'}, {'restart_gateway'},
    lock='global', names_node=True)
