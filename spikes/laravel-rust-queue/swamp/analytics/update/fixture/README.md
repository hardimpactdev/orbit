# Analytics update runtime fixture

Run the smoke check on the outer instance. It stages the pinned Plausible Community Edition v3.2.1, PostgreSQL, and ClickHouse images in `nested-gateway`. The Docker daemon, offline registry and upstream services use a disposable private namespace. The check creates and migrates an empty Analytics database, starts Plausible, confirms `/api/health`, and removes the containers, volumes and fixture directory.

```bash
assets=/home/agent/cargo-target/wave1-assets
./fetch-assets "$assets"
./smoke "$assets"
```

This verifies the runtime precondition for the already-applied Analytics update case. The paired operation workflow also needs independent Gateway admission and receipt evidence.
