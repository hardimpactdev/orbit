---
name: optimize-orbit-operation
description: Use when asked to make a public Orbit operation faster or simpler, or to reassess its duration or step count, including a new operation before release. Keeps the outcome proof frozen, compares old and new builds in alternating pairs on one golden world, and keeps only proven gains.
---

# Optimize one Orbit operation

There are two goals: a shorter duration and fewer steps. **Fewer steps with the proven outcome unchanged is a win on its own**, even when the time gained is small.

Start at the repository root with `AGENTS.md`, the Hard Invariants in `docs/design/architecture-charter.md` and [proofs/README.md](../../../proofs/README.md). Look for earlier trials of the operation in Git history and its reports. Take the most used, highest-impact operation first. A new operation first needs a working, proven implementation as the control.

## Freeze the outcome

1. Map the endpoint in `docs/openapi.json` or the MCP tool to its handler, operation kind, Hub job and Agent action: `rg -F '<kind>' crates docs/flows proofs`. One request can start several kinds.
2. Find its proof in the `catalog` of [proofs/run.ts](../../../proofs/run.ts): `chart` names the proof's own chart, `covers` the others it proves. The chart is `docs/flows/<family>/<command>.mmd`, the proof `proofs/<test>.test.ts`. Refusals, retries, lost replies and races are often Rust tests beside the handler.
3. Compare each chart step with an assertion that would catch a false success, including what must stay unchanged. Fill a gap first, in a commit of its own that both builds contain. Show that the new assertion fails on a plausible wrong result.
4. **From here the proof is frozen.** Never weaken, remove or edit an assertion, a fixture or a time limit to gain speed or to make a candidate pass. If the proof must change, the behavior changed, and that is no longer optimization: settle the behavior, correct the chart, and start both builds again.

This must print nothing at every comparison and at merge:

```sh
git diff --stat <control> <candidate> -- proofs/
```

## Know what a proof cannot show

- **Debug builds.** `proofs/build.ts` builds Cargo's debug profile. Absolute durations are not production numbers. Report only the difference between two builds, and expect work that is mostly computation to look slower than it is.
- **Disk sync is off.** The pools use `nobarrier`, the virtual machines `io.cache=unsafe`, and a ZFS pool for proofs `sync=disabled`. The cost of disk writes and `fsync` is invisible, so a change that adds or removes them needs its own measurement elsewhere.
- **No shared host.** Another slot, a CI job or a build changes the times. Time one proof in one slot with nothing else running.
- **The request travels through `incus exec`.** Its cost is in `admission_ms` and `terminal_ms` of both builds.

## Compare old and new in alternating pairs

Work on the proof machine, never on a host or fleet that serves. Its settings are in `/etc/orbit-proof/runner.env`, with `ORBIT_PROOF_GOLDEN=1`. A run accepts only a build of its own `HEAD`, so keep two clean checkouts, `control` and `candidate`, each with its build in a `WORLD_BIN` folder. `bun proofs/build.ts` writes `orbit-hub`, `orbit-hub-b`, `orbit-agent`, `orbit-dns` and `proof-build.json` to `${CARGO_TARGET_DIR:-target}/debug`. A proof with `conn: true` in the catalog also needs `proof-conn-server/`, which `bun proofs/lib/conn-server.ts` writes to `${CARGO_TARGET_DIR:-target}`.

Both builds must clone **the same golden world**. If the change touches a file in `inputs` of [proofs/lib/golden.ts](../../../proofs/lib/golden.ts), each build bakes its own world and removes the other's. Then no time gain can be claimed from pairs, only fewer steps. Run each build once before you count, so nothing is baked during a pair.

```sh
pgrep -af 'Runner.Worker|proofs/run.ts'   # must print nothing: no CI job, no other run
set -a; . /etc/orbit-proof/runner.env; set +a
proof=instance/deploy                     # the full name: --only takes every proof that contains it
for pair in 1 2 3 4 5; do
  for build in control candidate; do
    (cd "$build" && WORLD_BIN="$HOME/$build-bin" bun proofs/run.ts --only "$proof" --slot 0 --world-slots 1 --out "$HOME/pairs/$pair-$build") || exit 1
  done
done
```

- Always alternate: control, candidate, control, candidate. Never run all of one build first, because the host drifts.
- Measure the noise the same way, with the control in both places. **A gain within that noise does not count.** More pairs can settle it, a better-looking subset cannot.
- Set the metric, the smallest useful gain and the number of pairs before the first one. Keep every run, also the slow ones. Drop a pair only when a run failed or the host was shared, and say so.
- A failed run is no timing. A failure of the candidate is a wrong result until you know better.
- Check that both runs cloned the same world: `grep -ho '"golden":"[0-9a-f]*"' <out>/<lane>.log | sort -u` prints one equal key for both. The lane is the topology's name, such as `app`. A `bake` under `lanes[].up` in `summary.json` means the run made its world first, so it does not count.

## Read the receipts

The receipts are the only store. Add no other store, index or service. `<out>/<test, with - for />-receipt.json` holds the proof, `<out>/summary.json` the run (`passed`, `total_ms`, `lanes`, `leaked`). [proofs/lib/api.ts](../../../proofs/lib/api.ts) records every operation without any code in the proof:

| Key | Meaning |
| --- | --- |
| `operations[]` | the operations the proof asked for, in that order: `id`, `kind`, `node`, `status` and the three below |
| `admission_ms` | from the start of the request to the Hub's `202` |
| `terminal_ms` | from the start of the request to the Hub's own `finished_at`; `null` if the proof never read the end |
| `steps` | the phases the operation reported about itself; `null`, not zero, when its kind reports none |
| `automatic[]` | operations the Hub started by itself: the same keys without `admission_ms`, with `terminal_ms` counted from their creation |
| `facts[].progress[]` | `phase`, `state` and `seconds` of each phase, where the proof recorded the operation |
| `facts[].section`, `facts[].ms` | the length of a part of the proof, setup and checks included |
| `passed`, `build_sha`, `duration_ms` | whether it counts, which build it was, and the whole proof's length |

Compare one kind over a pair:

```sh
jq -rs --arg kind instance.deploy '
  map([.operations[] | select(.kind == $kind)]) | transpose[]
  | [.[0].status, .[1].status, .[0].admission_ms, .[1].admission_ms, .[0].terminal_ms, .[1].terminal_ms, .[0].steps, .[1].steps] | @tsv
' ~/pairs/1-control/instance-deploy-receipt.json ~/pairs/1-candidate/instance-deploy-receipt.json
```

The rows match by position, so the statuses must be equal. A proof may ask for the same kind in several situations: compare each row with its own partner and never average them. Where `steps` is `null`, count the steps in the chart before and after.

## Change one thing at a time

- Start with the longest phase, then with steps that repeat, wait or read back what an earlier step already proved. Speed comes mostly from independent steps of one operation that run in parallel.
- **Correct the chart before you change an order or remove a step**, then the code. Run steps in parallel only when neither needs the other's result, with a join before the next dependent step and a defined outcome when one of them fails.
- Keep admission, exclusion per target, atomicity, error codes, recovery after a restart, and one effect for a repeated order or a lost reply. Check a repeated key and a changed input against `crates/hub/src/api/idempotency.rs`.
- An earlier `202`, work moved behind the terminal status, or a faster poll is no gain.
- Attribute time inside a phase only with spans around the stage itself. Production `orbit-agent` logs at `INFO`, where `tracing::debug!` is invisible.

## Finish

At merge the code must match the operation's sequence diagram. The check covers the drawing, not the order at run time, so also read the chart beside the code: every arrow, `par` branch, join and refusal.

```sh
python3 docs/flows/build.py
python3 docs/flows/check.py
python3 -m unittest discover -s docs/flows
bun test ./proofs/offline/
python3 monorepo/check.py plan --diff <control>..<candidate>   # the other checks this diff needs
```

Then compare current `main` with the control. If the code, the proof or the chart changed there, rebase both and repeat the pairs. Never pool runs of different commits.

Keep the change if the frozen proof passes and it has fewer steps or a gain beyond the noise. Revert it if anything regressed. Stop at the agreed number of pairs, also without a winner.

Report the two commits, the proof, the pairs in order with every raw value, the noise, the steps before and after, and the limits above. Record rejected trials too, with what would justify another try. After each merged change, update the operation's report in Orbit Documents under `reports/`. Change this skill only when a lasting lesson or rule changed.
