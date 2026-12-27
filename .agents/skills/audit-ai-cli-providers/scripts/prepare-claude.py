"""Complete a private copy of the prepared Codex checkout for the saved Claude replay."""

import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile

SOURCE = "318b6bcd5274b74baa2c5803e60539405dd0f87c"
TARGET = "67cbebd6bbc3713fe48a4263532a1aeb3a53895c"
ARCHIVE_SHA256 = "3815880e77b941ac737161e1f50dd1d903ec6b6813b53bba050d469b73109b6d"


def git(root, *args, data=b""):
    return subprocess.check_output(
        ["git", "-C", root, "-c", "core.hooksPath=/dev/null", *args],
        input=data,
        env=dict(os.environ, GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="",
                 GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1"),
    )


def prepare(source, archive, output):
    if output.exists() or output.is_symlink():
        raise ValueError("destination must be new")
    if not (source / ".git").is_dir() or (source / ".git").is_symlink():
        raise ValueError("use a standalone prepared checkout")
    if git(source, "rev-parse", "HEAD").decode().strip() != SOURCE:
        raise ValueError(f"expected source {SOURCE}")
    git(source, "merge-base", "--is-ancestor", TARGET, "origin/main")
    git(source, "diff", "--quiet", TARGET, SOURCE, "--",
        "pnpm-lock.yaml", "pnpm-workspace.yaml", "package.json", "**/package.json")

    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != ARCHIVE_SHA256:
            raise ValueError("Claude source archive SHA-256 mismatch")

    # Copy the installed workspace too. Never share writable files with the input.
    output.mkdir(mode=0o700)
    subprocess.run(["cp", "-a", "--reflink=auto", "--", f"{source}/.", output], check=True)
    git(output, "diff", "--quiet", "HEAD", "--")
    blobs = {}
    for entry in git(output, "ls-tree", "-rz", TARGET).split(b"\0"):
        if not entry:
            continue
        meta, name = entry.split(b"\t", 1)
        mode, kind, oid = meta.split()
        if kind == b"blob":
            blobs[oid] = (mode, os.fsdecode(name))
    objects = git(output, "cat-file", "--batch-check=%(objectname)",
                  data=b"\n".join(blobs) + b"\n")
    missing = {}
    for line in objects.splitlines():
        if line.endswith(b" missing"):
            oid = line.split()[0]
            mode, path = blobs[oid]
            if mode not in (b"100644", b"100755"):
                raise ValueError(f"missing non-regular file {path}")
            missing[path] = oid
    print(f"{len(missing)} missing Git blobs")
    # Read only requested regular files. Never unpack paths or follow archive links.
    with tarfile.open(archive, "r|gz") as tar:
        for member in tar:
            # The archive holds one folder, named after the repository and the commit.
            root, _, path = member.name.partition("/")
            if not root.endswith(f"-{TARGET}") or path not in missing:
                continue
            if not member.isfile():
                raise ValueError(f"not a regular file: {member.name}")
            data = tar.extractfile(member).read()
            oid = missing.pop(path)
            if git(output, "hash-object", "--stdin", data=data).strip() != oid:
                raise ValueError(f"Git blob ID mismatch: {member.name}")
            git(output, "hash-object", "-w", "--stdin", data=data)
            print(oid.decode(), member.name)
    if missing:
        raise ValueError(f"absent from archive: {', '.join(missing)}")
    git(output, "checkout", "--quiet", "--detach", TARGET)
    git(output, "diff", "--quiet", "HEAD", "--")


if __name__ == "__main__":
    try:
        if len(sys.argv) != 4:
            raise ValueError("usage: prepare-claude.py CODEX_CHECKOUT SOURCE.tar.gz NEW_CHECKOUT")
        prepare(*map(Path, sys.argv[1:]))
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(f"Cannot prepare Claude checkout: {error}")
