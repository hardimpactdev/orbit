# Install one retained Schedule definition

Run the paired proof in the development Instance with an available `nested-gateway` guest. Pass the stock and candidate commits, candidate Rust Gateway and agent binaries, and the pinned NATS 2.15.2 Linux amd64 release archive.

```sh
./stage STOCK CANDIDATE /path/to/worker /path/to/orbit-agent /path/to/nats.tar.gz
```

Each leg invokes `ScheduleInstanceOperation::execute` against its own production Instance checkout, then reads the Operation through the ordinary Gateway API. The stock leg runs the existing parent and child workflows in a private Swamp server. The Rust leg uses the same PHP wrapper and a receipt-bound Rust worker. Both legs observe real systemd in disposable namespaces and verify the source link, exact unit bytes and ownership, disabled timer, absent obsolete paths, and absence of an automatic run.

The proof normalizes the generated Schedule UUID before comparing unit digests. Cleanup removes both namespaces and their private fixture state even if admission, execution, or verification fails.
