# Running T3 to Conn switch

The paired proof invokes the ordinary server-switch route twice, with one fresh T3 guest and one private Gateway database per leg. It stages the stock T3 and Conn executables on a read-only mount, creates an idle T3 thread without sending a turn, and verifies that the same thread is readable after the switch. Each leg independently verifies the installed drop-in, the active unit and the reported contract version. The Rust leg also requires the process observation, the pinned version read and the bound restart receipt.

Run `./run-pair pair` from the migration instance with `MIG_SWITCH_WORKER`, `MIG_SWITCH_AGENT` and `MIG_SWITCH_NATS` pointing to the rebuilt worker, rebuilt Node agent and verified NATS server. The launcher holds the shared nested fleet lock through teardown. Every native workflow run executes its cleanup job, and the launcher independently removes the guest, services, temporary Gateway database, credentials and staging directories even after a failure. The reported proof contains the public result, checked effects, run IDs and aggregate timings.

Use `./run-pair php` to run the stock leg alone. A stock result supplies only one side of the parity check.
