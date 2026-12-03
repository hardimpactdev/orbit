# Paired macOS enrollment proof

The queued candidate uses the existing Gateway entry points. Set `ORBIT_RUST_NODE_ADD_NAME` on the Gateway to the qualified Node name and `ORBIT_RUST_NODE_SSH_CONTROL_NODE` to the Swamp control Node ID on the Gateway and worker. The worker must share the Gateway SQLite store and hold the Swamp identity at `/etc/orbit/swamp-role-worker/ssh-identity`. Admission checks that the worker advertises the plan on that store. The saved engine owner governs retries, cancellation and settlement after admission.

Run the paired proof against a disposable nested Gateway. Use the same source commit for the Gateway and Rust binary. The NATS archive is pinned by the harness. All nested setup, testing and cleanup run under the shared host lock.

```sh
NODE_NESTED_PROOF=add flock -w 60 /srv/workspace/.git/wave12-nested-gateway.lock \
  spikes/laravel-rust-queue/swamp/node/worker_known_hosts/nested/stage \
  <source-commit> <orbit-agent> <rust-gateway-worker> <nats-2.15.2-linux-amd64.tar.gz>
```

The pair uses OpenSSH with a forced command on Linux. It supplies synthetic Darwin `uname` and `ifconfig` output and compares the ordinary keyed HTTP enrollment, observed architecture and pin, replay, hold release and peer file stability. The bus observation counts signed orders and receipts. The automatic known-hosts publication is a separate Operation.

For the approved live case, provide equivalent disposable, already-provisioned macOS peers for the stock PHP and Rust legs, or reset one disposable Mac to the same starting state between legs. Each leg needs a free address in the disposable fleet subnet already configured on an active WireGuard tunnel and reachable from the Swamp identity holder. Enable macOS Remote Login for the same existing account used as `user` and `orbit_user`. The bootstrap SSH endpoint and the tunnel SSH endpoint on port 22 must present the same operator-approved host key. Authorize both the Swamp and Gateway public keys before the run. The Node must be roleless and hold no Instances. Record the real Darwin architecture and independently compare the account, authorized keys, tunnel configuration and WireGuard key material before and after each leg using local checks that publish only verdicts. The synthetic pair does not exercise Apple hardware, the macOS SSH service, or a live WireGuard tunnel.
