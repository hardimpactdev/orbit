# Task pull request live pair

From the Orbit development Instance, run the private PHP and Rust Gateway legs with the selected revision, a Rust Gateway worker, NATS 2.15.2 and GitHub CLI.

~~~sh
spikes/laravel-rust-queue/swamp/tasks/pr_ready/live/run \
  GATEWAY_COMMIT /path/to/orbit-gateway-laravel-rust-queue /path/to/nats-server /path/to/gh
~~~

Each leg uses the ordinary authenticated API to take an approved same-repository head out of draft, then squash it. It checks the retained reviewers, the PR’s merged state, the base tip, both terminal results, keyed replay, grant issuance and revocation, and absence of Node steps. The GitHub fixture serializes head writers. The Rust worker runs the approved automatic-ready and exact-head merge plans. The private network and process namespaces contain both providers, and the runner removes the staging directory after exit.

This comparison covers the ordinary success path with a stable PR head. It does not cover manual review requests, a simultaneous head or base change, or a lost write response.
