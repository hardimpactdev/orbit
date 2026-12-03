# Public Schedule create

Set `ORBIT_RUST_FAMILIES=schedule` and `ORBIT_RUST_SOCKET` on PHP to select the Rust HTTP handler for `schedule:create`. Rust validates the peer, serving Node access, idempotency key and strict request body before asking the private engine worker to qualify the target across all four admission paths: Rust native cron (`rust_schedule_v1`), development container receipt plans (`trigger=container`), Swamp workflow publication (`trigger=swamp`), and retained Node-timer schedules (`trigger=node`).

## Paired proof

Stage `run-pair`, `gateway.php`, `tls-proxy.py`, `proof.yaml`, `gateway-rust` and `nats-server` in a fresh `/home/orbit/schedule-create-XXXXXXXX` directory inside `nested-gateway`, alongside migrated PHP and candidate checkouts, then run `schedule-create-paired` with ambient `CAP_NET_BIND_SERVICE` for the isolated loopback TLS proxy.
