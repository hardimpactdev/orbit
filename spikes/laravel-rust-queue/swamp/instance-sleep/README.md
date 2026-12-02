# Signed Instance Sleep R1

The approved [Sleep chart](../../instance-review.md#power-runtime-audit-under-delegated-approval) is commit `35b5391dc7f6eafa62fa89d1a341b903d8817993`, chart blob `1f4bf913cbb5bdd5b3ee7feb230b1a0f511a902d` and brief blob `daf819733f66dcbad8f4061268b6832cac87429d`. The implementation base is `2c6260c24ade4b38736d5efa58b4e1716a3cda7d` on Beast `gateway-rust-spike` 4225. The manual authenticated POST can select the Rust worker for a running, routed container on an active app-dev Node that advertises signed Sleep. PHP keeps the public refusals, replay and join, pre-lock Conn contribution and fleet cancellation. Rust validates the captured scope and owns issuance, receipt reconciliation and terminal projection.

## Paired fixture

The workflow runs each leg in a fresh private network and mount namespace on the existing nested app-dev Node. Both legs run the same pinned power executable, cached Ubuntu image, Caddy marker matcher, PHP HTTPS entry and two-second poll cadence. The stock leg stages default signed PHP `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Its local Reverb tenant and proof peer carry the genuine PHP-signed order to the unmodified executor relay and return the executor's lines to the stock Gateway subscriber. The candidate uses the PHP durable subscriber and the Rust worker with a private authenticated NATS server. The candidate admits from the captured runtime without loading an agent delivery or recipe.

The executor artifact is from `78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9` and has SHA-256 `6f2d7870e20b8d1292c512b3b4ea4bf762ecf50b051c51884f744594027150ca`. Its power, executor and executor-core sources match `2a8fecfcc3090e996cd60df88af48b29e6522399`. The candidate PHP source is `3efa8ba6d47c21fa62bfa656f11ee0027798affc`. Its Rust source tree and lockfile match the checkout used for the build at `a90fe5a309307df8bc65b3f8e451f7632dac2706`. The candidate binary SHA-256 is `2a28e5d063de0b0bf3820222a32c2c71d74bda4007c21ec82539772390cecc79`.

The proof records the first terminal public poll, the signed order and correlated result, ownership, the released fence and the independently read Incus init and memory counters. It checks the loaded Caddy matcher through the admin API and reads the marker directly on the Node. Cleanup removes both tagged Incus guests and their per-run files and processes. The native histories retain the setup, assertion and cleanup results. [Workflow](proof.yaml)

## Run on Beast 4225

Use `preflight` before starting a build or a proof. It checks the exact executor artifact and the existing Restart and Target Set run directories. Keep a single Cargo job and use a disk-backed target in `/home/agent`.

```bash
w=spikes/laravel-rust-queue/swamp/instance-sleep
"$w/preflight"
"$w/stage" init
"$w/stage" candidate <candidate-commit> <gateway-binary>
"$w/stage" listen
"$w/stage" swamp workflow validate instance-sleep-r1 --json
"$w/stage" swamp workflow run instance-sleep-r1 --input fixture=sr1-example --input candidate=rust-<12-hex-commit> --json
"$w/stage" stop
```

## Native result

Swamp run `0c975046-8afa-40a3-ae9f-df4855ba4395` passed both legs and both cleanup jobs. The first terminal public poll arrived at 6,407 ms on stock PHP and 4,316 ms on Rust. Each leg stored one signed power order and received one matching terminal result. Both reported `frozen` and a `ready` plan. The independent anonymous memory reads were 45,056 bytes on PHP and 0 bytes on Rust. Each guest retained the same init, had the marker on its Node and had a loaded Caddy matcher. Public polling showed the terminal result and the stored Operation released the fence. The proof made zero requests to the guest site. [Native assertion results, artifact IDs and partial runs](evidence.json)

The dedicated fixture SSH listener was stopped after the run. The nested app-dev Node's ordinary Instance was the sole remaining guest. Build and fixture artifacts are retained in the private proof staging directories for provenance.

## Checks

The focused Gateway suite passed 160 tests and 1,685 assertions. Both Rust Sleep tests passed with Cargo limited to one job. Scoped PHPStan, Pint, the docs build and lint, and Swamp workflow validation passed. The repository task check stopped during CI planning because the existing `spikes/` source root is unregistered. [Check results](evidence.json)
