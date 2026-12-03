# Signed public Valkey closure proof

Run from the outer development Instance. Use the disposable nested Gateway and app-dev guest. Supply a built Rust Gateway, a built executor with the host and Docker actions, and the pinned NATS server. Choose three unused ports on the nested Gateway.

~~~sh
MDBD_NATS_BIN=/absolute/path/to/nats-server \
MDBD_EXECUTOR_BIN=/absolute/path/to/orbit-executor \
MDBD_NATS_PORT=48753 \
apps/gateway-rust/swamp/database_server/destroy/run-proof \
  close /absolute/path/to/orbit-gateway 48751 48752
~~~

Both listeners use the ordinary PHP front controller and the disposable Gateway's SQLite store. The selected listener loads the candidate route file from a private app directory and forwards the PATCH to the Rust Unix socket. A private JetStream server carries the signed orders to a transient executor on app-dev. The executor gets a new X25519 private key at mode 0600. The runner enrolls its public key into the Rust listener and worker and removes the transient service, binaries, configuration, journals and socket on exit.

The Swamp jobs open the default user on each fixture and check that an encrypted blank connection password prevents closure. They then compare the accepted public Operations, check keyed replay, and prove that a new unauthenticated connection receives NOAUTH while an authenticated connection still receives PONG. Each leg also sends a fresh keyed PATCH after closure and checks that PHP owns the readiness Operation and returns the same closed result. Candidate evidence requires the Docker inspection, ACL save and published endpoint receipts under the Rust owner. The final job removes both fixture records, containers and retained data volumes. The run writes a sanitized JSON summary to stdout.

## Public credential admission

The `database-server-terminal-pass-through` workflow compares stock PHP and Rust credential admission on separate listeners. Stage `../destroy/fixture.py`, the shared Database User terminal runner and native-start dispatcher, the current Rust Gateway, and the Reverb subscriber as described in the [Database User proof](../../database_user/create/README.md). Install `../destroy/terminal-pass-through.yaml` in the stage's workflow directory. Supply the verified `valkey/valkey:8.1` image on the nested Node.

Run the shared terminal runner with `close-pass-through` as its fourth argument. It exercises HTTP closure and MCP readiness on the already-closed server, confirms keyed replay and NOAUTH on a fresh socket, and checks that authenticated PING succeeds. Run with `destroy-pass-through` to exercise process-backed removal over MCP, an HTTP refusal while a dependent connection exists, and retention of the data volume. Both scenarios compare authorized Activity and Operation events. They check that event sequences strictly increase and that the emitted terminal state agrees with persisted state. The payload comparison accounts for sequence advances from native step projection and cleanup.
