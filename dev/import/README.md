# Project import

A one-way import of the 38 slice 4 Projects from the running Orbit into an Omega Gateway (`orbit_import.py`). Nothing is
written to the running Orbit; its Instances are never stopped, snapshotted or reconfigured.

## Steps

```
# On Beast (reads the running Orbit through the orbit CLI and Incus, read only)
python3 dev/import/orbit_import.py plan --out ~/omega-import/plan.json
python3 dev/import/orbit_import.py export --plan ~/omega-import/plan.json --archives ~/omega-import/archives [--only a,b]

# Where the Omega Gateway answers
python3 dev/import/orbit_import.py apply --plan ~/omega-import/plan.json --archives ~/omega-import/archives \
  --api http://10.44.0.7:8452/api/v1 --token-file ~/omega-standing/etc/gateway.token \
  --node <app-dev node> --domain-suffix omega [--only a,b] [--dry-run | --records-only]
```

## What each Project gets

- The Project (slug, name, type, repository, source access, default branch, root; a generic Project its node when Omega
  knows it), its setup steps, dev deploy steps and Project processes. Steps and processes that exist by name are left as
  they are.
- Its `default` Instance on `--node`:
  - **adopted** when the old default is an active container Instance on Beast with its seed snapshot
    `seed-<seed_commit>`. `export` copies that existing snapshot into a stopped staging container in Incus project
    `default`, pool `orbit-tasks` (another pool: a full copy, no ZFS clone that keeps the old snapshot alive), removes
    its devices but the root disk and every unit file the old Orbit wrote to `/etc/systemd/system` (T3, the GitHub token
    timer, mail sockets, Process units) with their drop-ins and wants links, exports it and removes the staging
    container. `apply` uploads the archive (`POST /seed-archives`) and creates the default with `seed_archive`: the
    agent imports it as the container, gives it the project profile and a new ID map, moves the workspace to the branch
    head, keeps its `.env` (and `APP_KEY`), `vendor`, `node_modules` and the Phpactor index, runs the setup steps, and
    takes the Omega seed.
  - **fresh** otherwise (no default, a host checkout, a default on another node, no seed snapshot): the default is
    created from the Instance image.
- The old default's private Route, on Omega's domain suffix (`dlf.test` -> `dlf.omega`), as the default's domain.

Gaps (Routes with a web root or to feature or production Instances, docker Processes in development) are listed per
Project by the dry run and left out.

## Tests

`python3 -m unittest discover -s dev/import`
