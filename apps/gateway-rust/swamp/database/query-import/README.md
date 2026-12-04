# Public database query and import

Stage the current Rust Gateway and pinned NATS executable according to the [managed service proof](../../service-packaging/README.md). Load the PostgreSQL 18 and MySQL 8.4 images on the disposable nested app Node. The probe creates two isolated databases per driver and removes its containers, network, dumps and fixture rows on exit.

Run `gateway-database-query-import` in the nested Gateway's Swamp repository. Each leg goes through the same Gateway HTTP server and polls the resulting Operations. The default case imports a plain PostgreSQL dump larger than 2 MiB and a MySQL gzip dump that expands beyond 2 MiB. Run again with `--input '{"gzip_driver":"pgsql"}'` to reverse the formats. Both variants check writes and reads through HTTP and MCP and compare terminal projections. It verifies keyed replay across the two public surfaces, rejection without admission, the listener outage and the switch back to PHP.

The shared Reverb subscriber authenticates to the Orbit and Operation channels. The comparison checks the Activity and Operation notices, their ordering, visible progress and terminal sequence. The case also exercises unknown, inactive and no-access WireGuard peers.
