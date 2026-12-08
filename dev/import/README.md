# Project import

`orbit-gateway import` moves the 38 slice 4 Projects and their development seeds in one direction. The planner reads the source Gateway over HTTP and checks for existing seed snapshots on Beast.

## Plan

Run on Beast with access to the source Gateway and its Incus socket.

```sh
mkdir -p -m 700 "$HOME/orbit-import"
orbit-gateway import plan --api "$SOURCE_API" --out "$HOME/orbit-import/plan.json"
```

Set `SOURCE_API` to the source Gateway's `/api/v1` URL. Use `--token-file` if that Gateway requires bearer auth. Use `--incus-socket` when the socket is somewhere other than `/var/lib/incus/unix.socket`.

The plan records Projects, source settings, setup steps, dev deploy steps, Project processes, and the decision for each default Instance. It classifies an active container default on Beast with an existing `seed-<commit>` snapshot as adopted. Other repository Projects get a fresh default. Generic Projects receive a node if the destination recognizes it. Use `--only` with a comma-separated slug list to limit any subcommand.

## Export

Run on Beast with Incus 7.0.2 and access to its socket. Use `--incus-socket` to select a different socket.

```sh
orbit-gateway import export \
  --plan "$HOME/orbit-import/plan.json" --archives "$HOME/orbit-import/archives"
```

Each export reads an existing seed snapshot and copies it into a stopped, profile-free staging container in Incus project `default`, pool `orbit-tasks`. The separate pool makes the copy independent of the source snapshot. The exporter keeps the staging root disk, strips the other devices and source systemd units, drop-ins and matching wants links, then streams a portable Instance-only `<slug>.tar.zst` archive. It deletes staging before publishing the archive. Keep the archive directory private because the seed contains the workspace's `.env`, including `APP_KEY`.

## Apply

Set `DESTINATION_API` to the destination Gateway's `/api/v1` URL, `DESTINATION_NODE` to its app-dev node, and `DESTINATION_SUFFIX` to its private route suffix.

```sh
orbit-gateway import apply --plan "$HOME/orbit-import/plan.json" \
  --archives "$HOME/orbit-import/archives" --api "$DESTINATION_API" \
  --node "$DESTINATION_NODE" --domain-suffix "$DESTINATION_SUFFIX" --dry-run
```

- `--dry-run` makes GET requests and reports the decision and gaps for each selected Project.
- `--records-only` creates Projects, setup steps, dev deploy steps and supported Project processes. Existing steps and processes are kept by name.
- Apply with neither flag also creates a missing default Instance. It uploads archives for adopted defaults and passes their references to Instance creation. Instance creation keeps the adopted workspace's `.env` and runs the destination setup steps. The first plain private Route to the old default supplies the new default's domain. Routes with a web root or upstream, public Routes, Routes to other Instances, and unsupported development processes appear as gaps.
- Real apply keeps an existing active default. An existing default in any other state fails that Project and reports the Instance ID and state.

The source redacts process secrets. The plan lists a gap for each redacted `spec.environment` key and keeps its placeholder in the process spec. Replace each placeholder with its value in the private plan file before applying that Project. Apply checks the spec values and stops the affected Project before sending any writes. Keep the filled plan private and remove it when the import is complete.

Run apply from a caller the destination Gateway authorizes by WireGuard address. Real apply uses the destination's realtime WebSocket URL and a grant from `POST /api/v1/realtime/auth` to wait for Instance Operations.

## Tests

`dev/cargo.sh test -p orbit-gateway project_import` runs the importer against fake Gateway servers and a fake Incus socket. The captured slice 4 decisions cover 26 adopted defaults, 8 fresh defaults and 4 generic Projects.
