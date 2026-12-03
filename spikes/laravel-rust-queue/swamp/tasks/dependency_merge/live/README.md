# Dependency merge live pair

From the Orbit development Instance, run both private Gateway legs with the selected source and built Rust Gateway worker.

~~~sh
spikes/laravel-rust-queue/swamp/tasks/dependency_merge/live/run \
  GATEWAY_COMMIT /path/to/orbit-gateway-laravel-rust-queue /path/to/nats-server /path/to/gh
~~~

Each leg admits a non-copy batch task with a passed handoff and published PR. The fixture supplies a production placement and the required CI and smoke evidence. Its Composer lock changes one package from 1.0.0 to 1.0.1. The private HTTPS forge and registry serve the exact commit contents and package metadata.

The Rust leg validates the deployed read-only provider’s identity on Swamp before admission. It revokes that provider’s read grant before the worker requests write access, checks the captured base, makes one squash on the exact head, and confirms the result by readback. The proof compares public receipts, independent forge state and keyed replay. The runner removes its private Swamp, Gateway, and process namespaces.
