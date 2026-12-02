server_sha=ac3cb949ee5157222a42dff55af991dde7b1e93676a3f3ee3e1d16c99ccd39e6
worker_sha=ac3cb949ee5157222a42dff55af991dde7b1e93676a3f3ee3e1d16c99ccd39e6
export ORBIT_ENGINE_KINDS=process.restart
export ORBIT_RUST_PROCESS_SOCKET="$D/private/process.sock" ORBIT_RUST_ENGINE_SOCKET="$D/private/engine.sock"
handler_socket=$ORBIT_RUST_PROCESS_SOCKET
server=(env SPIKE_PROCESS_SOCKET="$handler_socket" SPIKE_TRACE_FAMILY_INGRESS=1 "$release/gateway" serve)
worker=(env SPIKE_TRACE_ENGINE_DELIVERIES=1 "$release/gateway" engine:worker)
