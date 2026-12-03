# Signed public Valkey closure proof

Run from the outer development Instance. Use the disposable nested Gateway and app-dev guest. Supply a built Rust Gateway, a built executor with the host and Docker actions, and the pinned NATS server. Choose three unused ports on the nested Gateway.

~~~sh
MDBD_NATS_BIN=/absolute/path/to/nats-server \
MDBD_EXECUTOR_BIN=/absolute/path/to/orbit-executor \
MDBD_NATS_PORT=48753 \
spikes/laravel-rust-queue/swamp/database_server/destroy/run-proof \
  close /absolute/path/to/orbit-gateway-laravel-rust-queue 48751 48752
~~~

Both listeners use the ordinary PHP front controller and the disposable Gateway's SQLite store. The selected listener loads the candidate route file from a private app directory and forwards the PATCH to the Rust Unix socket. A private JetStream server carries the signed orders to a transient executor on app-dev. The executor gets a new X25519 private key at mode 0600. The runner enrolls its public key into the Rust listener and worker and removes the transient service, binaries, configuration, journals and socket on exit.

The Swamp jobs open the default user on each fixture and check that an encrypted blank connection password prevents closure. They then compare the accepted public Operations, check keyed replay, and prove that a new unauthenticated connection receives NOAUTH while an authenticated connection still receives PONG. Each leg also sends a fresh keyed PATCH after closure and checks that PHP owns the readiness Operation and returns the same closed result. Candidate evidence requires the Docker inspection, ACL save and published endpoint receipts under the Rust owner. The final job removes both fixture records, containers and retained data volumes. The run writes a sanitized JSON summary to stdout.
