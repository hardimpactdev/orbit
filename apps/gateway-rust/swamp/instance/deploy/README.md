# Host Deploy fast-forward

Run the same manual Deploy against two disposable app-dev host checkouts. Each starts at the parent of the public branch head. The configured Project step writes the actual HEAD to a private fixture path in the checkout. The stock leg uses the legacy workflow. The Rust leg uses signed Git orders and reads, plus one private Swamp script step, with the original Operation bound to Rust.

Run `./run-pair` on Shark. Set `MIG_HOST_DEPLOY_AGENT` to the rebuilt agent, `MIG_HOST_DEPLOY_WORKER` to the rebuilt Rust Gateway worker, and `MIG_HOST_DEPLOY_NATS` to the verified NATS server. The launcher holds the shared fleet proof lock during preparation, execution and cleanup. It checks the outer and nested filesystems before preparation and removes both fixtures after their runs.

The proof checks the ordinary deploy response, deployment history and seed projection. The Node independently checks the working branch, HEAD, fetched remote-tracking ref, script output and unrelated sentinel. Both legs must return the same commit and clean up their fixtures.

The stock leg sets its proxy in the disposable repository. The Rust leg uses the same relay through the executor service environment. Both run against the same source, checkout revision and Project step.
