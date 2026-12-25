# Live proofs

These tests drive a real Gateway and real Agents in disposable Incus guests. They cover what a simulation cannot: nftables, systemd, nested Incus, Btrfs, binary swaps and live HTTPS.

```sh
bun proofs/run.ts                    # every topology, side by side
bun proofs/run.ts deploy firewall    # only these
bun test ./proofs/offline/           # the engine itself, no Incus (pull request CI runs this)
```

`run.ts` builds the candidates for `HEAD` if needed. It then brings up one world per topology, runs its proofs with a reset between them, binds each receipt to the running build, and always tears down. It writes logs, receipts and `summary.json` to `--out`, and fails if anything of its own is left behind.

## Settings

| Variable | Effect |
| --- | --- |
| `ORBIT_PROOF_PROJECT` | Incus project for guests, images and volumes. Default `default`. |
| `ORBIT_PROOF_POOL` | An existing ZFS pool for the guests. Unset, each world makes a disposable `dir` or loop-file Btrfs pool. |
| `ORBIT_PROOF_GOLDEN=1` | Clone enrolled worlds instead of enrolling each time. Needs `ORBIT_PROOF_POOL`. |
| `ORBIT_PROOF_INCREMENTAL=1` | Incremental candidate builds. |
| `WORLD_RUNNER_FORWARDING` | `1` or `0` forces the bridge's iptables rules on or off. Unset, they are added when the `FORWARD` policy is `DROP`. |

A host that keeps golden worlds needs its own project and pool:

```sh
zfs create -o mountpoint=legacy -o sync=disabled <zpool>/orbit-proofs
incus storage create orbit-proofs zfs source=<zpool>/orbit-proofs
incus project create orbit-proofs -c features.images=true -c features.profiles=true -c features.storage.volumes=true
```

Nothing in this pool outlives a host crash usefully, so `sync=disabled` is safe there and removes most of the package installer's waiting. Never set it on a pool that holds anything else.

## Golden worlds

A golden world is one enrolled world per topology and slot, stopped and snapshotted. `up` clones it, replaces every candidate binary while the clones are stopped, and starts them. `attest` then hashes each staged and running binary against `proof-build.json`, so a run always proves `HEAD`.

What a golden world does reuse is the result of enrollment by an earlier candidate. Its recipe key therefore covers the topology, base image, Station, subnet and the sources that shape enrollment (`inputs` in [lib/golden.ts](lib/golden.ts)). A change to any of them, or seven days of age, bakes a new one. If you change enrollment code outside that list, add it there, or run once without `ORBIT_PROOF_GOLDEN`.

A golden world keeps the Station it was baked with, because every Conn merge publishes a new one. Set `WORLD_STATION_COMMIT` and `WORLD_STATION_SHA256` to choose another.

The nested pools need Btrfs. A golden topology therefore keeps one loop-file Btrfs pool per slot, `golden-<topology>-<slot>`, where clones and resets are subvolume snapshots. Do not replace them with block volumes on the ZFS pool. OpenZFS handles every zvol change of a zpool in one thread, which waits without a limit when a zvol it must remove is in use again. Parallel worlds then stall for minutes, and so does every other Incus project on that zpool.

Each topology and slot owns one subnet in `10.241.0.0/16`. Pass `--slot 1` to run a second copy beside the first. `bun proofs/world.ts prune-golden` removes superseded, expired and abandoned templates.
