"""Which publishers this repository's workflows may run: reviewed code, not a setting.

    python3 tools/ci-plan/publishing.py <name>            # prints enabled=true|false (GITHUB_OUTPUT)
    python3 tools/ci-plan/publishing.py --require <name>  # exits 1 unless <name> is enabled

`publishing.json` holds one switch per publisher:

- `builds-main`: the rolling `builds-main` release: ci.yml's Hub and Agent builds (github.py
  publish), their retention in prune-main-builds.yml (github.py prune) and conn-server-linux.yml's Linux Conn Server archives (github.py conn-server-publish and
  conn-server-prune);
- `builds-rehearsal`: the isolated rolling `builds-rehearsal` release, the same publishers run with
  `--rehearsal` (github.py REHEARSAL). It is its own switch: turning it on never turns on, or stands
  in for, `builds-main`, and a rehearsal never reads, writes or prunes a `builds-main` asset;
- `static-php`: static-php.yml's releases of the static PHP builds;
- `core-yaml-nightly`: core-yaml-nightly.yml's upgrade job, which also needs its repository
  variables and runner.

`builds-main` is on: it keeps Orbit's existing main builds, which the Hub and agents fetch
(fleet releases). They run only for a main push that changed the Hub or the Agent. The Linux
Conn Server builds only for a main push that selects it (conn_server.py select). `static-php` publishes missing native builds after proof.
`builds-rehearsal` and `core-yaml-nightly` are off until their own reviewed opt-in. Changing a switch is a reviewed
change to this file: it sits under tools/ci-plan, so the change runs every check cold, and a main push reuses
a proof only with main's own copy. The planner still describes the releases a change would make;
the workflows and the write itself read this switch. Conn Server releases have their own reviewed
switch, `PUBLISH_APPROVED` in conn/apps/server/tools/release/release-lib.mjs.
"""

from __future__ import annotations

import json
from pathlib import Path
import sys

FILE = Path(__file__).resolve().parent / "publishing.json"
PUBLISHERS = ("builds-main", "builds-rehearsal", "static-php", "core-yaml-nightly")


class PublishingError(Exception):
    pass


def load(path: Path | None = None) -> dict[str, bool]:
    """The switches; refuses a file that is not exactly one boolean per known publisher."""
    path = path or FILE
    try:
        data = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise PublishingError(f"{path}: {error}") from error
    if not isinstance(data, dict) or set(data) != set(PUBLISHERS):
        raise PublishingError(f"{path}: expected exactly the switches {list(PUBLISHERS)}")
    if not all(isinstance(value, bool) for value in data.values()):
        raise PublishingError(f"{path}: every switch must be true or false")
    return data


def enabled(name: str, path: Path | None = None) -> bool:
    if name not in PUBLISHERS:
        raise PublishingError(f"unknown publisher {name!r}")
    return load(path)[name]


def require(name: str, path: Path | None = None) -> None:
    if not enabled(name, path):
        raise PublishingError(f"publishing {name} is off (tools/ci-plan/publishing.json); nothing is written")


def main(argv=None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    try:
        if len(args) == 2 and args[0] == "--require":
            require(args[1])
            print(f"publishing {args[1]}: enabled")
            return 0
        if len(args) == 1:
            print(f"enabled={'true' if enabled(args[0]) else 'false'}")
            return 0
    except PublishingError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    print("usage: publishing.py [--require] <name>", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
