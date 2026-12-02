# Public unmanaged database removal proof

Run `public-paired.yaml` in a private Swamp repository on `nested-gateway`.
Provide the path to `public-paired.py` as `helper`, a fresh
`mdb-record-<12 hex digits>` as `fixture`, and the URLs of two isolated PHP
listeners bound to the Gateway WireGuard address. Both listeners use the nested
Gateway database. Set `ORBIT_RUST_DATABASE_SOCKET` to an empty string on
`stock` and to a deliberately absent private socket on `routed`.

The workflow registers two unmanaged Valkey connection records through the
stock public endpoint. It deletes one through each listener and compares the
HTTP 200 projections and record absence. A repeat routed DELETE must return
HTTP 503, confirming the configured socket is selected for the absent-target
control. The final job removes any surviving fixture record and checks both
slugs. No Valkey server or executor order is needed for record-only removal.
