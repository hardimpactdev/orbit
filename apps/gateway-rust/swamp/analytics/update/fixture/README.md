# Analytics update runtime fixture

Run the smoke check on the outer instance. It stages the pinned Plausible Community Edition v3.2.1, PostgreSQL, and ClickHouse images in `nested-gateway`. The Docker daemon, offline registry and upstream services use a disposable private namespace. The check creates and migrates an empty Analytics database, starts Plausible, confirms `/api/health`, and removes the containers, volumes and fixture directory.

```bash
assets=/home/agent/cargo-target/wave1-assets
./fetch-assets "$assets"
./smoke "$assets"
```

This verifies the runtime precondition for the already-applied Analytics update case. The paired operation workflow also needs independent Gateway admission and receipt evidence.

## Gateway pair

The paired workflow seeds the Gateway with Plausible v3.2.0 metadata and starts the pinned v3.2.1 container with the requested Process spec. It sends the ordinary update request, reads the terminal Operation and repeats the idempotent request. It checks the version projection, released fence, container identity and start time, and the live health endpoint.

```bash
./stage <stock-commit> <candidate-commit> \
  /home/agent/cargo-target/debug/orbit-gateway-laravel-rust-queue \
  /home/agent/cargo-target/debug/orbit-agent "$assets"
```

The stock leg runs the native Analytics workflow with a disposable SSH host. The Rust leg uses the private engine socket and signed Docker and health steps. Pass `stock-only` as the final argument to run the stock leg independently.
