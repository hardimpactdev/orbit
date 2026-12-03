#!/usr/bin/env python3
"""Check that the files-backend locks fence native Git writers."""
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory


def check(repo, packed):
    def git(*args):
        return subprocess.run(
            ["git", "-C", repo, "-c", "user.name=Proof", "-c",
             "user.email=proof@example.invalid", *args],
            capture_output=True, text=True, check=False,
        )

    assert git("init", "-q", "--ref-format=files", "-b", "draft").returncode == 0
    assert git("commit", "-qm", "initial", "--allow-empty").returncode == 0
    initial = git("rev-parse", "HEAD").stdout.strip()
    assert git("commit", "-qm", "source", "--allow-empty").returncode == 0
    source = git("rev-parse", "HEAD").stdout.strip()

    gitdir = Path(repo) / ".git"
    if packed:
        assert git("pack-refs", "--all").returncode == 0
        assert (gitdir / "packed-refs").is_file()
        assert not (gitdir / "refs/heads/draft").exists()
    with TemporaryDirectory(dir=gitdir) as stage_dir:
        stages = Path(stage_dir)
        locks = [
            gitdir / name for name in (
                "HEAD.lock", "refs/heads/draft.lock", "refs/heads/final.lock",
                "packed-refs.lock", "config.lock",
            )
        ]
        held = []
        try:
            for lock in locks:
                os.close(os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
                held.append(lock)
            blocked = git("commit", "-qm", "concurrent", "--allow-empty")
            assert blocked.returncode != 0
            assert "HEAD.lock" in blocked.stderr or "draft.lock" in blocked.stderr
            assert git("symbolic-ref", "HEAD").stdout.strip() == "refs/heads/draft"
            assert git("rev-parse", "refs/heads/draft").stdout.strip() == source
            assert git("show-ref", "--verify", "refs/heads/final").returncode != 0
            blocked = git("pack-refs", "--all")
            assert blocked.returncode != 0 and "packed-refs.lock" in blocked.stderr

            destination = gitdir / "refs/heads/final"
            published = stages / "destination"
            published.write_text(source + "\n")
            published.replace(destination)
            blocked = git("update-ref", "refs/heads/final", initial, source)
            assert blocked.returncode != 0 and "final.lock" in blocked.stderr
            assert git("rev-parse", "refs/heads/final").stdout.strip() == source
        finally:
            for lock in reversed(held):
                lock.unlink()
    assert git("commit", "-qm", "after release", "--allow-empty").returncode == 0
    assert git("rev-parse", "refs/heads/draft").stdout.strip() != source


if __name__ == "__main__":
    for packed in (False, True):
        with TemporaryDirectory() as worktree:
            check(worktree, packed)
    print("Native Git writers are blocked with both loose and packed source refs.")
