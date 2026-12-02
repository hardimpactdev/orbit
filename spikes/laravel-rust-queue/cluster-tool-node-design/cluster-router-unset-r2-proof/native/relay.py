"""Bind the operation-specific fixture to the proven private Swamp FIFO relay."""
import hashlib
import importlib.util
import os
from pathlib import Path
import subprocess
import sys

BASE = Path("/srv/inner-pool/orbit-4225-complete-build.qkrHKx")
RELAY = BASE / "executor-proof-10ca914a.cziHrLFk/harness/run-leg.py"
RELAY_HASH = "b4159118399b1c808b93880a3436fbfa85dc825ecdf18348f85a37d72a036f0f"
STEP_HASH = "e79806f4d9289965ac4355d62e0dd120bb88a3bd98c63f1914484269bd969ada"
WORKFLOW = "cluster-router-unset-no-residue"

def main():
    os.umask(0o077)
    job = Path(sys.argv[1]).resolve(strict=True)
    leg = sys.argv[2]
    assert job.parent == BASE and job.name.startswith("cluster-unset-native-4225.")
    assert leg in {"php", "rust"}
    assert (job / "local-regression-verified").read_text().strip() == "passed"
    assert hashlib.sha256(RELAY.read_bytes()).hexdigest() == RELAY_HASH
    runner_step = RELAY.with_name("runner-step").read_bytes()
    assert hashlib.sha256(runner_step).hexdigest() == STEP_HASH
    here = job / "harness/native"
    (here / "runner-step").write_bytes(runner_step.replace(b"executor-proof-4225-10ca914a-", b"cluster-unset-r2-4225-"))
    (here / "workflow-executor-proof.yaml").write_bytes((here / "workflow.yaml").read_bytes())

    specification = importlib.util.spec_from_file_location("executor_proof_runner", RELAY)
    runner = importlib.util.module_from_spec(specification)
    specification.loader.exec_module(runner)
    runner.HERE = here
    runner.WORKFLOW = WORKFLOW
    remote = f"/home/orbit/cluster-unset-r2-4225-{leg}"
    state = job / leg

    def fixture(job, leg, action):
        return subprocess.run([str(here / "fixture"), str(job), leg, action],
                              capture_output=True, timeout=60, check=False)

    runner.fixture = fixture
    try:
        qualification = fixture(job, leg, "qualify")
        runner.record(state, "qualification.json", qualification.stdout)
        runner.record(state, "qualification.stderr", qualification.stderr)
        qualification.check_returncode()
        runner.stage(remote, state, qualification.stdout)
        try:
            return runner.exchange(remote, job, leg, "run")
        finally:
            runner.remove(remote)
            (state / "runner-cleanup").write_text("absent\n")
    finally:
        cleanup = fixture(job, leg, "cleanup")
        runner.record(state, "launcher-cleanup.json", cleanup.stdout)
        runner.record(state, "launcher-cleanup.stderr", cleanup.stderr)
        cleanup.check_returncode()

if __name__ == "__main__":
    sys.exit(main())
