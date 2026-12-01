"""The files that every clone of a default needs, placed in the default before its seed, and the seed's manifest.

Root runs it in the default container in the seed phase, after the app-user swap and before the snapshot. Stdin is JSON:
`{"items": [...], "ca": "<the Node's Orbit root>", "workspace": "/srv/workspace", "services_digest": "<sha256>"}`. `items` are the clone-identical items of the
executor's `instance.prepare` (file, link, folder, trust, nss), and each is placed as that primitive places it. Then the manifest
`/etc/orbit/seed-manifest.json` records, for each item's paths, what the seed holds: content digests, owners, modes and link
targets, the trust bundle's certificates, the NSS store's lines and the trust module's package version. It also records the
default's Orbit units that no clone keeps, whether the workspace is clean as a task copy's clean reads it, and the digest of the
services part the default holds. A clone's prepare
reads the manifest once and places only what differs (docs/reference/executor.md#instanceprepare).

Prints one JSON line: `{"placed": <count>, "units": <count>}`. Names only. With the argument `clean`, it only records whether the
workspace is clean, right before the snapshot with the Processes stopped, and prints `{"workspace_clean": <bool>}`.
"""

import hashlib
import json
import os
import pwd
import shutil
import stat
import subprocess
import sys

MANIFEST = "/etc/orbit/seed-manifest.json"
# The agent folder's owner: root, so the agent reads it and writes nothing in it.
FOLDER_OWNER = (0, 0)
AGENT_IGNORE = "/home/agent/.config/git/ignore"
# The nested fleet's operator tunnel at each boot (tasks/instance-fleet-start.yml); the executor names it too (fleet.rs `TUNNEL_UNIT`).
FLEET_TUNNEL_UNIT = "orbit-inner-fleet-tunnel.service"
# The folders and rules of instance.prepare's purge, with no unit of the clone's own.
PURGE = [
    # The operator tunnel's boot unit stays in every clone (instance.fleet_ready).
    ("/etc/systemd/system/multi-user.target.wants", lambda n: n.startswith("orbit-") and n.endswith(".service") and n != FLEET_TUNNEL_UNIT),
    ("/etc/systemd/system", lambda n: (n.startswith("orbit-process-") and n.endswith(".service"))
     or (n.startswith("orbit-schedule-") and n.endswith((".service", ".timer"))) or n.startswith("orbit-node-service-")),
    ("/etc/orbit/processes", lambda n: True),
    ("/etc/systemd/system/sockets.target.wants", lambda n: n.startswith("orbit-node-service-")),
    ("/etc/systemd/system/timers.target.wants", lambda n: n.startswith("orbit-schedule-") and n.endswith(".timer")),
    ("/etc/orbit/schedules", lambda n: n.endswith((".sh", ".complete"))),
]


def digest(data):
    return hashlib.sha256(data).hexdigest()


def parents(path, uid, gid):
    """The missing folders above a path, below /, /home and /etc, made for its owner: 0755 for root, 0700 for anyone else."""
    missing = []
    parent = os.path.dirname(path)
    while parent not in ("", "/", "/home", "/etc") and not os.path.isdir(parent):
        missing.append(parent)
        parent = os.path.dirname(parent)
    for folder in reversed(missing):
        os.mkdir(folder, 0o755 if uid == 0 else 0o700)
        os.chown(folder, uid, gid)


def write(path, data, uid, gid, mode):
    with open(path, "wb") as stream:
        stream.write(data)
    os.chown(path, uid, gid)
    os.chmod(path, int(mode, 8))


def can_access_as(path, mode, uid=None, gid=None):
    """Checks effective kernel access (owner, group, supplementary groups, and POSIX ACLs) for `uid`/`gid`."""
    if uid is None or uid == os.geteuid():
        return os.access(path, mode)
    if os.geteuid() != 0:
        return os.access(path, mode)
    pid = os.fork()
    if pid == 0:
        try:
            try:
                pw = pwd.getpwuid(uid)
                target_gid = pw.pw_gid if gid is None else gid
                os.initgroups(pw.pw_name, target_gid)
                os.setgid(target_gid)
            except KeyError:
                os.setgid(uid if gid is None else gid)
            os.setuid(uid)
            ok = os.access(path, mode)
        except OSError:
            ok = False
        os._exit(0 if ok else 1)
    _, status = os.waitpid(pid, 0)
    return os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0


def stat_as(path, uid=None, gid=None):
    """Returns `(st_dev, st_ino)` if `uid`/`gid` can stat and read `path` via the kernel's own lookup (enforcing containing
    directory permissions, POSIX ACLs, and Linux's single 40-hop MAXSYMLINKS budget), or None otherwise."""
    if uid is None or uid == os.geteuid() or os.geteuid() != 0:
        try:
            st = os.stat(path)
            return (st.st_dev, st.st_ino) if os.access(path, os.R_OK) else None
        except OSError:
            return None
    r_fd, w_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r_fd)
        try:
            try:
                pw = pwd.getpwuid(uid)
                target_gid = pw.pw_gid if gid is None else gid
                os.initgroups(pw.pw_name, target_gid)
                os.setgid(target_gid)
            except KeyError:
                os.setgid(uid if gid is None else gid)
            os.setuid(uid)
            st = os.stat(path)
            if os.access(path, os.R_OK):
                os.write(w_fd, f"{st.st_dev},{st.st_ino}".encode())
                os.close(w_fd)
                os._exit(0)
        except OSError:
            pass
        os.close(w_fd)
        os._exit(1)
    os.close(w_fd)
    with os.fdopen(r_fd, "rb") as stream:
        data = stream.read()
    _, status = os.waitpid(pid, 0)
    if os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0 and b"," in data:
        dev, ino = data.decode().split(",", 1)
        return (int(dev), int(ino))
    return None


def non_root_reader():
    """The non-root reader for world-readable CA trust links (`agent`, else `nobody`, else None)."""
    for user in ("agent", "nobody"):
        try:
            pw = pwd.getpwnam(user)
            return {"uid": pw.pw_uid, "gid": pw.pw_gid}
        except KeyError:
            pass
    return None


def consumer_identity(path, owner=None):
    """The (uid, gid) of the consumer for `path` (explicit owner, else `agent` under /home/agent, else None)."""
    if owner:
        return owner["uid"], owner["gid"]
    if path.startswith("/home/agent/"):
        try:
            pw = pwd.getpwnam("agent")
            return pw.pw_uid, pw.pw_gid
        except KeyError:
            pass
    return None, None


def resolve_dir_strict(folder, uid=None, gid=None, hops=None):
    """Resolves `folder` component by component in filesystem order using a shared `hops` counter (max 40 total hops).
    Returns None if any component is missing, not a directory, untraversable, or exceeds 40 symlink hops."""
    if hops is None:
        hops = [0]
    cur = "/"
    pending = [p for p in folder.split("/") if p and p != "."]
    while pending:
        part = pending.pop(0)
        if part == "..":
            cur = os.path.dirname(cur)
            continue
        nxt = os.path.join(cur, part)
        if os.path.islink(nxt):
            hops[0] += 1
            if hops[0] > 40:
                return None
            sym_target = os.readlink(nxt)
            if os.path.isabs(sym_target):
                cur = "/"
            pending = [p for p in sym_target.split("/") if p and p != "."] + pending
        elif os.path.isdir(nxt):
            if not can_access_as(nxt, os.X_OK, uid, gid):
                return None
            cur = nxt
        else:
            return None
    return cur if os.path.isdir(cur) and can_access_as(cur, os.X_OK, uid, gid) else None


def resolved(path, target, uid=None, gid=None, initial_hops=0):
    """A link target as the absolute path it names from the directory that actually contains the link, resolving parent
    directory symlinks in filesystem order with one shared 40-hop budget. Returns None if any traversed directory component
    (or the final component when `target` ends with `/`) is missing, untraversable, or exceeds 40 hops."""
    hops = [initial_hops]
    base_dir = resolve_dir_strict(os.path.dirname(path), uid, gid, hops=hops)
    if base_dir is None:
        return None
    raw = target if os.path.isabs(target) else os.path.join(base_dir, target)
    trailing_slash = target.endswith("/")
    trimmed = raw.rstrip("/")
    if not trimmed:
        return "/"
    if trailing_slash:
        return resolve_dir_strict(trimmed, uid, gid, hops=hops)
    parent, base = os.path.split(trimmed)
    if base in (".", ".."):
        return resolve_dir_strict(trimmed, uid, gid, hops=hops)
    real_parent = resolve_dir_strict(parent or "/", uid, gid, hops=hops)
    if real_parent is None:
        return None
    return os.path.join(real_parent, base)


def held_target(path, owner=None):
    """The resolved target of the link at `path`, or None when nothing is there or the target is untraversable. Anything else
    there, or a failed read, raises: a failed inspection is never taken for a missing link."""
    uid, gid = consumer_identity(path, owner)
    try:
        return resolved(path, os.readlink(path), uid, gid, initial_hops=1)
    except FileNotFoundError:
        return None


def link(path, target, owner=None):
    """Writes the link only when it is missing or names another file: a correct link is never unlinked and made again."""
    uid, gid = consumer_identity(path, owner)
    if os.path.islink(path):
        target_abs = target if os.path.isabs(target) else os.path.join(os.path.dirname(path), target)
        try:
            req_st = os.stat(target_abs)
            req_id = (req_st.st_dev, req_st.st_ino)
        except OSError:
            req_id = None
        if req_id is not None:
            if stat_as(path, uid, gid) == req_id:
                return
        else:
            held = held_target(path, owner)
            wanted = resolved(path, target, uid, gid, initial_hops=0)
            if held is not None and wanted is not None and held == wanted:
                return
    elif os.path.lexists(path):
        # Raises on non-symlink (same contract as os.readlink) so a failed inspection is never taken for a missing link.
        os.readlink(path)
    if os.path.lexists(path):
        os.remove(path)
    os.symlink(target, path)


def subject_hash(pem):
    done = subprocess.run(["openssl", "x509", "-noout", "-subject_hash"], input=pem, capture_output=True, check=False)
    value = done.stdout.decode().strip()
    return value if done.returncode == 0 and len(value) == 8 else None


def certificates(text):
    return sorted({digest("".join(part.split("-----END CERTIFICATE-----")[0].split()).encode())
                   for part in text.split("-----BEGIN CERTIFICATE-----")[1:] if "-----END CERTIFICATE-----" in part})


def installed(package):
    try:
        status = open("/var/lib/dpkg/status").read()
    except OSError:
        return None
    for stanza in status.split("\n\n"):
        fields = dict(line.split(": ", 1) for line in stanza.splitlines() if ": " in line and not line.startswith(" "))
        if fields.get("Package") == package and fields.get("Architecture") == "amd64" and fields.get("Status") == "install ok installed":
            return fields.get("Version")
    return None


def strip_posix_acl(path):
    """Strips any inherited POSIX ACL xattrs from `path`, ignoring missing or unsupported xattrs."""
    for attr in ("system.posix_acl_access", "system.posix_acl_default"):
        try:
            os.removexattr(path, attr, follow_symlinks=False)
        except (AttributeError, OSError):
            pass


def has_posix_acl(path):
    """Whether `path` carries a POSIX ACL xattr that could deny `agent` despite 0644/0755 mode bits."""
    try:
        attrs = os.listxattr(path, follow_symlinks=False)
    except (AttributeError, OSError):
        return False
    return "system.posix_acl_access" in attrs or "system.posix_acl_default" in attrs


def folder_held(value):
    """Whether the folder holds exactly these files with this content, its `.skills` folder, readable files, traversable
    directories, no POSIX ACLs and no link: a seed run then leaves it as it is."""
    base = value["path"]
    if os.path.islink(base) or not os.path.isdir(base) or not os.path.isdir(base + "/.skills"):
        return False
    held = {}
    for top, dirs, names in os.walk(base):
        if (stat.S_IMODE(os.lstat(top).st_mode) & 0o555) != 0o555 or has_posix_acl(top):
            return False
        for name in dirs + names:
            if os.path.islink(os.path.join(top, name)):
                return False
        for name in names:
            full = os.path.join(top, name)
            st = os.lstat(full)
            if not stat.S_ISREG(st.st_mode) or (stat.S_IMODE(st.st_mode) & 0o444) != 0o444 or has_posix_acl(full):
                return False
            held[os.path.relpath(full, base)] = open(full, "rb").read()
    return held == {entry["path"]: entry["content"].encode() for entry in value["files"]}


def place(item, ca):
    (kind, value), = item.items()
    if kind == "file":
        if value.get("parents"):
            parents(value["path"], value["uid"], value["gid"])
        write(value["path"], value["content"].encode(), value["uid"], value["gid"], value["mode"])
    elif kind == "link":
        owner = value.get("owner")
        if owner:
            parents(value["path"], owner["uid"], owner["gid"])
        link(value["path"], value["target"], owner)
    elif kind == "folder":
        if folder_held(value):
            return
        shutil.rmtree(value["path"], ignore_errors=True)
        for entry in value["files"]:
            path = value["path"] + "/" + entry["path"]
            os.makedirs(os.path.dirname(path), mode=0o755, exist_ok=True)
            write(path, entry["content"].encode(), *FOLDER_OWNER, "0644")
        os.makedirs(value["path"] + "/.skills", mode=0o755, exist_ok=True)
        for top, _, names in os.walk(value["path"]):
            strip_posix_acl(top)
            os.chmod(top, 0o755)
            for name in names:
                full = os.path.join(top, name)
                strip_posix_acl(full)
                os.chmod(full, 0o644)
        if not folder_held(value):
            raise RuntimeError("instance.seed_folder_unreadable")
    elif kind == "trust":
        folder, path = value["hash_directory"], value["path"]
        new = subject_hash(ca.encode())
        if os.path.isfile(path):
            stale = subject_hash(open(path, "rb").read())
            if stale and stale != new and os.path.lexists(f"{folder}/{stale}.0"):
                os.remove(f"{folder}/{stale}.0")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        write(path, ca.encode(), value["uid"], value["gid"], value["mode"])
        named = folder + "/" + os.path.basename(path).removesuffix(".crt") + ".pem"
        reader = non_root_reader()
        link(named, path, reader)
        link(f"{folder}/{new}.0", named, reader)
        bundle = folder + "/ca-certificates.crt"
        text = open(bundle).read()
        if not set(certificates(ca)) <= set(certificates(text)):
            with open(bundle, "a") as stream:
                stream.write(("" if not text or text.endswith("\n") else "\n") + ca + ("" if ca.endswith("\n") else "\n"))
    elif kind == "nss":
        if not os.path.isdir(value["home"]) or installed(value["library"]) != value["version"]:
            return
        for folder in value["directories"]:
            if not os.path.isdir(folder):
                os.mkdir(folder, int(value["directory_mode"], 8))
                os.chown(folder, value["uid"], value["gid"])
        store = open(value["path"]).read() if os.path.isfile(value["path"]) else None
        if store is None or value["entry"].splitlines()[0] not in store.splitlines():
            content = value["entry"] if not store else store + ("" if store.endswith("\n\n") else "\n" if store.endswith("\n") else "\n\n") + value["entry"]
            write(value["path"], content.encode(), value["uid"], value["gid"], value["mode"])


def held_file(path):
    stat = os.lstat(path)
    return {"sha256": digest(open(path, "rb").read()), "uid": stat.st_uid, "gid": stat.st_gid, "mode": format(stat.st_mode & 0o7777, "04o")}


def record(items, ca):
    files, links, folders, bundles, nss = {}, {}, {}, {}, {}
    for item in items:
        (kind, value), = item.items()
        path = value.get("path")
        if kind == "file" and os.path.isfile(path) and not os.path.islink(path):
            files[path] = held_file(path)
        elif kind == "link" and os.path.islink(path):
            links[path] = held_target(path)
        elif kind == "folder" and os.path.isdir(path):
            held = {}
            for top, _, names in os.walk(path):
                for name in names:
                    full = os.path.join(top, name)
                    held[os.path.relpath(full, path)] = digest(open(full, "rb").read())
            folders[path] = {"files": held, "skills": os.path.isdir(path + "/.skills")}
        elif kind == "trust":
            folder = value["hash_directory"]
            named = folder + "/" + os.path.basename(path).removesuffix(".crt") + ".pem"
            if os.path.isfile(path):
                files[path] = held_file(path)
            reader = non_root_reader()
            uid, gid = consumer_identity(named, reader)
            for name in (named, f"{folder}/{subject_hash(ca.encode())}.0"):
                if os.path.islink(name) and stat_as(name, uid, gid) is not None:
                    links[name] = held_target(name, reader)
            bundle = folder + "/ca-certificates.crt"
            if os.path.isfile(bundle):
                bundles[bundle] = certificates(open(bundle).read())
        elif kind == "nss" and os.path.isfile(path):
            nss[path] = {"lines": open(path).read().splitlines(), "version": installed(value["library"])}
    return {"files": files, "links": links, "folders": folders, "bundles": bundles, "nss": nss}


def agent_digest(items):
    """The digest of the agent folder and the links into it as this default holds them, read from disk: the folder's path, each
    file's content digest, and each link's resolved target (RefreshDefaultAgentInstructions::digest renders the same form). None
    without a folder item."""
    folder = next((value["path"] for item in items for kind, value in item.items() if kind == "folder"), None)
    if folder is None or not os.path.isdir(folder):
        return None
    real_folder = os.path.realpath(folder)
    files = {}
    for top, _, names in os.walk(folder):
        for name in names:
            full = os.path.join(top, name)
            files[os.path.relpath(full, folder)] = digest(open(full, "rb").read())
    links = {}
    for item in items:
        for kind, value in item.items():
            if kind == "link" and os.path.islink(value["path"]):
                uid, gid = consumer_identity(value["path"], value.get("owner"))
                held_id = stat_as(value["path"], uid, gid)
                if held_id is None:
                    continue
                req = value.get("target")
                if isinstance(req, str) and req.startswith(folder + "/"):
                    try:
                        req_st = os.stat(req)
                        if held_id == (req_st.st_dev, req_st.st_ino):
                            links[value["path"]] = req
                            continue
                    except OSError:
                        pass
                target = held_target(value["path"], value.get("owner"))
                if target is None:
                    continue
                if target.startswith(real_folder + "/"):
                    links[value["path"]] = folder + target[len(real_folder):]
                elif target.startswith(folder + "/"):
                    links[value["path"]] = target
    return digest(json.dumps({"folder": folder, "files": files, "links": links}, sort_keys=True, separators=(",", ":")).encode())


# The mail sockets' wants links (DevelopmentMail): the manifest records those the default holds after its mail setup, read from disk, so
# a clone finds them held. None is placed here: mail decides which socket is enabled.
MAIL_WANTS = "/etc/systemd/system/sockets.target.wants"


def mail_links():
    held = {}
    if os.path.isdir(MAIL_WANTS):
        for name in sorted(os.listdir(MAIL_WANTS)):
            path = MAIL_WANTS + "/" + name
            if name.startswith("orbit-mail-") and name.endswith(".socket") and os.path.islink(path):
                held[path] = held_target(path)
    return held


def units():
    gone = []
    for folder, goes in PURGE:
        if os.path.isdir(folder):
            gone += [folder + "/" + name for name in sorted(os.listdir(folder)) if goes(name)]
    return gone


def workspace_clean(workspace):
    """Whether a task copy's clean would find nothing: no hidden index flag, and no change or untracked file as its Git reads them."""
    git = ["runuser", "-u", "agent", "--", "git", "-c", "safe.directory=" + workspace, "-c", "core.quotePath=false",
           "-c", "core.excludesFile=" + AGENT_IGNORE, "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"]
    env = dict(os.environ, HOME="/home/agent", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1", LC_ALL="C")
    flags = subprocess.run(git + ["ls-files", "-v", "-z"], cwd=workspace, env=env, capture_output=True, check=False)
    status = subprocess.run(git + ["status", "--porcelain", "--ignore-submodules=none", "--untracked-files=all"], cwd=workspace, env=env,
                            capture_output=True, check=False)
    hidden = any(entry[:1] in (b"S", b"s") or entry[:1].islower() for entry in flags.stdout.split(b"\0") if len(entry) > 2)
    return flags.returncode == 0 and status.returncode == 0 and not hidden and status.stdout == b""


def main():
    data = json.load(sys.stdin)
    if sys.argv[1:] == ["clean"]:
        # Right before the snapshot, with the Processes stopped: the manifest's word on the tree is what the seed holds.
        with open(MANIFEST) as stream:
            manifest = json.load(stream)
        manifest["workspace_clean"] = workspace_clean(data["workspace"])
        write(MANIFEST, (json.dumps(manifest, sort_keys=True) + "\n").encode(), 0, 0, "0644")
        print(json.dumps({"workspace_clean": manifest["workspace_clean"]}))
        return
    for item in data["items"]:
        place(item, data["ca"])
    # Not clean until the seed phase checks the tree right before the snapshot (`clean`).
    # The digest of the services part the default holds (InstanceContainer::servicesDigest): a clone whose own digest matches, with
    # nothing else to start, skips that part.
    recorded = record(data["items"], data["ca"])
    recorded["links"].update(mail_links())
    manifest = {"version": 1, **recorded, "units": units(), "workspace_clean": False, "agent_digest": agent_digest(data["items"]),
                "services_digest": data.get("services_digest")}
    os.makedirs(os.path.dirname(MANIFEST), exist_ok=True)
    write(MANIFEST, (json.dumps(manifest, sort_keys=True) + "\n").encode(), 0, 0, "0644")
    print(json.dumps({"placed": len(data["items"]), "units": len(manifest["units"])}))


if __name__ == "__main__":
    main()
