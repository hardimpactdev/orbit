#!/usr/bin/env python3
"""Use Btrfs storage for the disposable Gateway deploy pair."""
import json
import subprocess
import sys
from pathlib import Path


def main():
    source, *arguments = sys.argv[1:]
    scope = {"__name__": "orbit_release_fixture", "__file__": source}
    exec(compile(Path(source).read_bytes(), source, "exec"), scope)
    if scope["PROJECT"] != "orbit-releases" or arguments[1:2] != ["gateway"]:
        raise ValueError("the fixture supports only the disposable Gateway release project")

    def require_fixture_pool(record):
        pool = record["expanded_devices"]["root"]["pool"]
        if pool != "inner" or scope["pool_info"](record)["driver"] != "btrfs":
            raise ValueError("the deploy fixture requires the inner Btrfs pool")

    def measure_live(record):
        require_fixture_pool(record)
        name = record["name"]
        if not name.startswith("gateway-"):
            raise ValueError("the fixture can measure only its live release")
        root = Path("/srv/inner-pool/pool/containers") / f"orbit-releases_{name}" / "rootfs"
        output = subprocess.check_output(["du", "-sxB1", "--", str(root)], text=True, timeout=120)
        return int(output.split()[0])

    scope["live_release_size"] = measure_live
    # Incus still snapshots, copies and cleans the preparer. Btrfs has no ZFS clone chain to detach.
    scope["require_clone_copy"] = require_fixture_pool
    result = scope["main"](arguments)
    print(json.dumps(result) if isinstance(result, dict) else result)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"release.container_command_failed: {error.cmd[0]} exited {error.returncode}")
    except (subprocess.TimeoutExpired, ValueError, OSError) as error:
        sys.exit(str(error))
