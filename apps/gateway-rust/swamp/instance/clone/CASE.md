# Production Clone with a private preview

Run the persistent Swamp workflow with `./run-proof php anonymous` against the stock PHP revision. Use `./run-proof rust anonymous` with `MIG_CLONE_GATEWAY`, `MIG_CLONE_AGENT`, and `MIG_CLONE_NATS` pointing to the rebuilt worker, rebuilt agent, and pinned NATS server. The `private` scenario uses disposable GitHub App credentials and a fixture HTTPS repository that requires authentication.

The Swamp controller runs on `nested-gateway`. The two Node identities run in an isolated mount and network namespace on `nested-app-prod`. Each proof creates its own Gateway database, accounts, checkouts, Caddy configuration, certificates, and Git repository. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` for the whole run and checks each filesystem against the 75% limit.

The workflow submits Clone through the Gateway API, waits for terminal settlement, and verifies the requested owner. It checks the active Instance and private preview, the exact release commit and origin, the untouched candidate, and the linked environment's contents and permissions. The trusted TLS request must return the stock undeployed preview response with status 503. The cleanup job stops the namespace and verifies that the fixture account and home disappeared. The launcher removes fixture staging and temporary access.

Stock Clone checks recursive submodule status and refuses candidates with submodules before creating a release. The `submodules` scenario initializes a two-level submodule tree and checks refusal and release of the Instance lock for both owners.
