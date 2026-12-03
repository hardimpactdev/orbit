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


def check_lock_ownership_after_exit(repo):
    def git(*args):
        return subprocess.run(
            ["git", "-C", repo, "-c", "user.name=Proof", "-c",
             "user.email=proof@example.invalid", *args],
            capture_output=True, text=True, check=False,
        )

    assert git("init", "-q", "--ref-format=files", "-b", "draft").returncode == 0
    assert git("commit", "-qm", "seed", "--allow-empty").returncode == 0
    commit = git("rev-parse", "HEAD").stdout.strip()
    gitdir = Path(repo) / ".git"
    head = gitdir / "HEAD.lock"
    source = gitdir / "refs/heads/draft.lock"
    foreign = gitdir / "refs/heads/final.lock"
    with TemporaryDirectory(dir=gitdir) as stage_dir:
        stages = Path(stage_dir)
        for token in ("head", "source", "final"):
            (stages / token).write_text("one disposable operation\n")
        foreign.touch(exist_ok=False)

        # The child exits between claiming the native locks and recording any
        # progress. The hard link is itself the ownership record.
        child = os.fork()
        if child == 0:
            try:
                os.link(stages / "head", head)
                os.link(stages / "source", source)
            except OSError:
                os._exit(1)
            os._exit(0)
        _, status = os.waitpid(child, 0)
        assert os.waitstatus_to_exitcode(status) == 0
        assert os.path.samefile(stages / "head", head)
        assert os.path.samefile(stages / "source", source)
        assert not os.path.samefile(stages / "final", foreign)
        blocked = git("commit", "-qm", "concurrent", "--allow-empty")
        assert blocked.returncode != 0 and ("HEAD.lock" in blocked.stderr or "draft.lock" in blocked.stderr)
        assert git("rev-parse", "HEAD").stdout.strip() == commit

        for token, lock in [("final", foreign), ("source", source), ("head", head)]:
            if os.path.samefile(stages / token, lock):
                lock.unlink()
        assert foreign.exists()
        assert not source.exists() and not head.exists()
    assert git("commit", "-qm", "after recovery", "--allow-empty").returncode == 0


if __name__ == "__main__":
    for packed in (False, True):
        with TemporaryDirectory() as worktree:
            check(worktree, packed)
    with TemporaryDirectory() as worktree:
        check_lock_ownership_after_exit(worktree)
    print("Native Git writers are blocked with loose and packed refs. Inode-bound locks remain attributable after an interrupted process.")
