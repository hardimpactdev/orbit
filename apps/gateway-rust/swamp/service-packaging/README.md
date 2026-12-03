# Managed Rust Gateway proof

Run this workflow on the disposable `nested-gateway`. It uses the release archive installer, the release role's systemd assets, the ordinary FrankenPHP Gateway, the real nested SQLite store, and authenticated NATS. It leaves the existing PHP-FPM Gateway and its configuration cache in place.

Stage `/run/orbit-rust-packaging/release.zip` with `index.html` and the compiled Rust binary under the `.orbit-gateway-rust` archive entry. Stage the pinned `nats-server` binary from the release named by `GatewayBus::artifact()` in the same directory. The role's PHP and FrankenPHP binaries must be available under `/opt/orbit-runtime/current/php/8.5/bin`. Use the nested Gateway's Swamp Club environment and run `gateway-rust-service` from a Swamp repository that contains the workflow file.

The probe waits for both Rust services, verifies that PHP handles the firewall read with its default configuration, then opts in and waits for a Rust-admitted firewall write to settle. It verifies filesystem and peer credential checks separately. It kills the HTTP process with SIGKILL and observes PHP's 503 while the stale socket exists. After recovery, it clears the enabled list and removes the rule through PHP. It uses nested Node 3 and TCP port 49283.
