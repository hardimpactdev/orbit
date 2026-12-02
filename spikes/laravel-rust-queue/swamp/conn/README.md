# Conn stock PHP feature baselines

Each `proof.yaml` calls the stock PHP feature tests for its operation and asserts successful fixture removal. Set `repo` to the absolute path of this checkout on the Swamp worker and `vendor` to an installed Gateway development vendor directory. The worker needs PHP 8.5, Python 3, Git, Bash, GNU coreutils. The helper archives the pinned stock source, regenerates its MCP manifest and runs Pest with a private temporary directory and in-memory SQLite. Copy the workflow into the disposable Swamp repository’s `workflows/` directory as `workflow-conn-<operation-with-hyphens>-php-baseline.yaml`. Validate and run it using the matching workflow name. The helper also accepts the operation suffix, checkout path and vendor path directly.

The tests cover PHP admission and projection using fake provider or Swamp boundaries. Their evidence does not establish a native Swamp dispatch, Conn 0.7.0 server effects, target notices, or PHP–Rust parity. The live acceptance cases are in the individual operation briefs.

The helper removes its unique fixture on exit, including a test error or timeout, and verifies its removal before printing results. Raw test output and generated files stay inside the fixture. Evidence records the nested Swamp run ID, the assertion verdict and sanitized test counts.
