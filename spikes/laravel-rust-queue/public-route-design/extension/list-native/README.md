# Extension List R3 native comparison

The approved [chart](../list-r3.mmd) and [brief](../list-r3.md) scope this comparison to one ordinary GET per leg on the same isolated regular SQLite file. The native driver uses the existing authenticated Swamp CLI and an isolated repository on `nested-gateway`. The two front controllers use separate PHP-FPM processes on the same disposable HTTPS listener, and the caller uses the existing nested application Node's WireGuard interface. Setup verifies each actual opened database outside action timing.

## Matched release

The stock PHP pin is `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. Its Rust source tree matches `14c3cb29ca0b9101d8733bc1a7384fc4470b145e`. Compose the candidate tree with `git merge-tree --write-tree 12e31ef8ce39ace868fe9f44cd52f7fceba54c3a IMPLEMENTATION_COMMIT` and build that tree's spike with a disk-backed Cargo target. Run the focused Rust module test and a release build on that tree once the build slot is available. The stage script takes the implementation commit and the exact built binary and archives the stock and matched PHP source without changing the running nested Gateway's release.

Stage the two runtime trees only from the isolated author worktree. Run the workflow once as `orbit` from the staged native repository. Verify `swamp workflow validate extension-list-r3-pair --json` before `swamp workflow run extension-list-r3-pair --json`. Capture the JSON run and its history, the fixture's printed evidence directory, and the source and artifact hashes. The fixture reserves port 18463 on the nested Gateway WireGuard address and refuses a busy port.

The fixture uses the existing pinned host entry for the nested WireGuard caller. Before and after the two GETs it captures the fixture file's identity, settings and durable row counts. PHP records stock settings SELECTs at the list call site and records private exchanges through its HTTP client. SQLite traces actual SELECT statements on the retained Rust connection. The comparison checks the public wire and request ID, exact results, counts, and cleanup. PHP's dispatch service and queue observers are scoped to the ordinary request.
