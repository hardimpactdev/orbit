# Slice 6 clone proofs

Run the Rust proof executable on Beast in disposable fan-out clones. It checks the clone marker and uses the clone's private Hub, app Nodes, Caddy, and Fleet Root CA. GitHub App registration and webhook deliveries use a fixture server inside the clone. The application checkout reads the public Laravel Prompts repository.

## Run

Build the proof executable from this checkout.

```sh
dev/cargo.sh build --locked -p orbit-slice6-proof
```

Set each clone's checkout to the same full runtime SHA. Build and install it on the first clone with `orbit-clone.sh runtime`. Relay the built Hub, message bus and agent to the other clones with `orbit-host-copy.sh --runtime`.

```sh
dev/fanout/orbit-clone.sh runtime orbit-s6-proof-release
dev/fanout/orbit-host-copy.sh --runtime beast:orbit-s6-proof-release beast:orbit-s6-proof-ingress
dev/fanout/orbit-host-copy.sh --runtime beast:orbit-s6-proof-release beast:orbit-s6-proof-services
```

Copy the executable into each clone and run its case group. For example, run the production group as follows.

```sh
incus file push --mode=0755 --project orbit-instances-nested \
  target/debug/orbit-slice6-proof orbit-s6-proof-release/usr/local/bin/orbit-slice6-proof
dev/fanout/fanout-proof.sh --host beast orbit-s6-proof-release slice6-production \
  -- orbit-slice6-proof production
```

| Group | Fixture and verdict |
| --- | --- |
| `production` | Fresh app-dev and app-prod guests. Proves clone, build-step refusal, capacity admission, three exact readiness responses, public check, atomic release switch, rollback, automatic deploy pause and resume, and 24 concurrent wake requests. A ZFS release pool is required for ZFS capacity evidence. |
| `ingress` | Fresh clone with an empty app-prod guest, which becomes the ingress Node. Proves managed Caddy coexistence listeners, atomic upstream switch and switch-back under continuous HTTPS requests, and service on the standard listener. |
| `services` | Fresh app-dev and app-prod guests. Proves Node Schedule lifecycle, separate LAN and WireGuard addresses, and a Docker Node service reachable through the Instance ACL only while attached. |
| `github` | Clone with an empty GitHub App registration. Proves install, register, one-time callback, show, sync, signed fixture delivery, adopt, and destroy. |

Use a fresh clone for a repeated mutating group. The runner exits nonzero on a failed assertion. The fan-out wrapper records the clone, runtime, exit status, and output. Request loops report observed bodies and count every transport error and non-200 response as a failure.

See [the Beast run](evidence-2026-12-09.md) for the recorded results.
