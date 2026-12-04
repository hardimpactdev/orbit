# Live workspace reader parity

Use a disposable nested fleet with an active app-dev Node reachable by pinned Gateway SSH. The fixture runs with no network device in its copy. The PHP harness clones the Gateway database into a temporary file before changing the recorded Instance ID and workspace baseline.

1. On the app-dev Node, launch `instance-91001` from its prepared Orbit Instance image in `orbit-instances`, with `security.idmap.isolated=true` and no network device.
2. As `agent` in the copy, initialize `/srv/workspace` as a Git repository on `task-proof`. Commit `tracked.txt` as the baseline, then change it in a second commit. Create untracked `baseline.txt`, `new.txt` and `.env`.
3. Build the Gateway Rust test binary with `CARGO_BUILD_JOBS=2` and stage the executable that contains `read_live_workspace` at `/tmp/orbit-workspace-read-proof` on the nested Gateway. The test binary runs under the Gateway account. The NATS bus is absent for this SSH case.
4. Import `proof.yaml` into the disposable Swamp repo and run `gateway-workspace-read-ssh` with the first commit as `baseline`. The stock fixture takes the placement from Instance 2 on the app-dev Node. Remove the proof copy and staged executable after the run.

The reader responses compare byte for byte with their observed `read_at` and `duration_ms` omitted. Each response must report one unpushed commit and only `new.txt` as untracked. This case exercises pinned SSH with the recorded baseline. It does not exercise either signed transport.

Run `ed2c5ec9-cddc-4e32-ba59-8f9e6fe608e9` passed both the comparison and verdict.
