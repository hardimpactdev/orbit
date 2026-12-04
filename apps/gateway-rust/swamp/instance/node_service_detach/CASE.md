# detach-one-local-proxy-preserves-sibling

Run `./run-pair` on the migration Instance with `MIG_DETACH_WORKER`, `MIG_DETACH_AGENT`, and `MIG_DETACH_NATS` pointing to the rebuilt Rust Gateway worker, rebuilt orbit-agent and verified NATS server. The launcher holds the shared fleet lock from staging through teardown. Each leg runs the same persistent Swamp workflow with a fresh guest, distinct fixture credentials and disposable Gateway database. The PHP leg uses its released direct workflow and the Rust leg advertises its capabilities on the fixture machine bus.

The fixture proves both proxy services forward separate markers before submitting the public DELETE. The assertion requires HTTP 202, the terminal result, removal of the selected record, both unit files, enablement link, assigned listener and owned ACL rule. The retained service keeps its invocation, forwards the same marker and retains its ACL entry. An unrelated ACL rule stays in place. The pair compares the complete result after checking each leg’s fixture-specific Instance ID.

The cleanup job checks guest, workload, firewall and ACL removal. The launcher repeats teardown after stopping the disposable worker and verifies the fixture directories, temporary SSH authorization, and staging processes are gone. Evidence saves the public result, operation and run IDs, completion times, receipt count and cleanup result.
