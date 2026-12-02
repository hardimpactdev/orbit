server_sha=f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985
worker_sha=f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985
export ORBIT_ENGINE_KINDS=process.start,process.stop
export ORBIT_RUST_PROCESS_SOCKET="$D/private/process.sock" ORBIT_RUST_ENGINE_SOCKET="$D/private/engine.sock"
handler_socket=$ORBIT_RUST_PROCESS_SOCKET
server=(env SPIKE_PROCESS_SOCKET="$handler_socket" SPIKE_TRACE_FAMILY_INGRESS=1 "$release/gateway" serve)
worker=(env SPIKE_TRACE_ENGINE_DELIVERIES=1 "$release/gateway" engine:worker)
