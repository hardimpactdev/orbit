#!/usr/bin/env python3
"""Read the disposable Gateway database and target filesystem without using the API result."""
import hashlib
import json
import re
import sqlite3
import stat
import subprocess
import sys
import urllib.parse
from pathlib import Path


def digest(value):
    return hashlib.sha256(value).hexdigest()


def tree(path, skip=lambda path: False):
    facts = []
    for child in sorted(path.rglob("*")):
        if skip(child):
            continue
        st = child.lstat()
        if child.is_symlink():
            content = str(child.readlink())
        elif child.is_file():
            content = digest(child.read_bytes())
        else:
            content = None
        facts.append((str(child.relative_to(path)), st.st_mode, st.st_uid, st.st_gid, content))
    return facts


def command(root, *args):
    return subprocess.run(
        list(args) if root == Path("/") else ["chroot", str(root), *args], capture_output=True, timeout=15, check=False,
        env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LC_ALL": "C"},
    )


def apt(root, db, config):
    name = config["name"]
    assert re.fullmatch(r"[a-z0-9][a-z0-9-]{0,62}", name)
    node = config["node_id"]
    row = db.execute(
        "SELECT id, status FROM apt_repositories WHERE node_id=? AND name=?", (node, name),
    ).fetchone()
    paths = {
        "key": root / f"etc/apt/keyrings/orbit-{name}.gpg",
        "preferences": root / f"etc/apt/preferences.d/orbit-{name}.pref",
        "source": root / f"etc/apt/sources.list.d/orbit-{name}.sources",
    }
    present = [label for label, path in paths.items() if path.exists() or path.is_symlink()]
    definition = config["definition"]
    hosts = list(dict.fromkeys(urllib.parse.urlsplit(uri).hostname for uri in definition["uris"]))
    expected_source = (
        "Types: deb\n"
        f"URIs: {' '.join(definition['uris'])}\n"
        f"Suites: {' '.join(definition['suites'])}\n"
        f"Components: {' '.join(definition['components'])}\n"
        f"Architectures: {' '.join(definition.get('architectures', ['amd64']))}\n"
        f"Signed-By: /etc/apt/keyrings/orbit-{name}.gpg\n"
    )
    expected_pins = "\n".join(f'Package: *\nPin: origin "{host}"\nPin-Priority: 1\n' for host in hosts)
    lists = root / "var/lib/apt/lists"
    prefixes = config["index_prefixes"]
    assert prefixes and all(re.fullmatch(r"[a-zA-Z0-9_.:%-]+_", item) for item in prefixes)
    own_index = lambda path: path.name.startswith(tuple(prefixes))
    matches = len(present) == 3 and all(
        stat.S_ISREG(st.st_mode) and stat.S_IMODE(st.st_mode) == 0o644 and (st.st_uid, st.st_gid) == (0, 0)
        for st in (path.lstat() for path in paths.values())
    )
    if matches:
        key = command(root, "gpg", "--no-options", "--batch", "--homedir", "/tmp",
                      "--with-colons", "--show-keys", f"/etc/apt/keyrings/orbit-{name}.gpg")
        # A primary fingerprint immediately follows each pub record in this listing.
        records = key.stdout.decode().splitlines()
        fingerprints = [following.split(":")[9] for record, following in zip(records, records[1:])
                        if record.startswith("pub:") and following.startswith("fpr:")]
        matches = (
            key.returncode == 0
            and fingerprints == [definition["signing_key"]["fingerprint"]]
            and digest(paths["key"].read_bytes()) == config["keyring_digest"]
            and paths["source"].read_text() == expected_source
            and paths["preferences"].read_text() == expected_pins
        )
    neighbor_repos = db.execute(
        "SELECT id, node_id, name, status, definition FROM apt_repositories WHERE node_id<>? OR name<>? ORDER BY id",
        (node, name),
    ).fetchall()
    return {
        "repository_id": row[0] if row else None,
        "repository_status": row[1] if row else None,
        "fixtures_present": present,
        "dpkg_digest": digest((root / "var/lib/dpkg/status").read_bytes()),
        "index_digest": digest(json.dumps(tree(lists)).encode()),
        "publication_matches": bool(matches),
        "index_visible": command(root, "apt-cache", "show", "--", config["fixture_package"]).returncode == 0
                         and any(own_index(path) and "_Packages" in path.name for path in lists.iterdir()),
    }, [neighbor_repos, tree(root / "etc/apt", lambda path: path in paths.values()), tree(lists, own_index)]


def release(root, db, config, operation):
    node, package = config["node_id"], config["package"]
    pin = config["release"]
    release_root, link = (root / pin[field].lstrip("/") for field in ("root", "link"))
    assert release_root.is_dir() and link.parent.is_dir()
    link_present = link.is_symlink() or link.exists()
    target = link.readlink() if link.is_symlink() else None
    target_file = root / str(target).lstrip("/") if target and target.is_absolute() else None
    version_dir = None
    matches = False
    if target_file and target_file.is_relative_to(release_root):
        relative = target_file.relative_to(release_root)
        version_dir = release_root / relative.parts[0]
        if operation:
            op_id, state = operation
            suffix = f"engine-{op_id}" if state.get("engine", {}).get("owner") == "rust" else state.get("swamp_run_id")
            matches = relative == Path(f"{config['version']}-{suffix}") / pin["source"]
    markers = matches and all(
        path.is_file() and not path.is_symlink() and path.read_text() == expected + "\n"
        for path, expected in ((version_dir / ".orbit-version", config["version"]),
                               (version_dir / ".orbit-binary", pin["source"]))
    )
    binary_digest = None
    if matches and target_file.is_file() and target_file.resolve() == target_file:
        st = target_file.stat()
        if st.st_uid == 0 and st.st_mode & 0o111:
            binary_digest = digest(target_file.read_bytes())
    row = db.execute(
        """SELECT t.status, m.status FROM tools t JOIN tool_managers m ON m.id=t.tool_manager_id
           WHERE t.node_id=? AND t.package=? AND m.name='release'""", (node, package),
    ).fetchone()
    interruption = {}
    if operation and config.get("release_scenario"):
        identifier, _ = operation
        status, held = db.execute("SELECT status, lock_key IS NOT NULL FROM operations WHERE id=?",
                                  (identifier,)).fetchone()
        interruption = {
            "held": bool(held), "status": status,
            "publication_sent": db.execute(
                "SELECT 1 FROM operation_engine_steps WHERE operation_id=? AND name='publish-link' "
                "AND status='sent' AND first_order_expires_ms IS NOT NULL", (identifier,)
            ).fetchone() is not None,
            "prepared_trees": sum(path.is_dir() and (path / ".orbit-binary").is_file()
                                  and (path / ".orbit-version").is_file() for path in release_root.iterdir()),
            "archives": sum(path.name.startswith((".stage-", ".archive-")) for path in release_root.iterdir()),
            "tool_failure": db.execute(
                "SELECT failed_operation, error_code, installed_version FROM tools WHERE node_id=? AND package=?",
                (node, package),
            ).fetchone(),
        }
    return {
        **interruption, "link_present": link_present,
        "link_matches": matches,
        "markers_match": markers,
        "binary_digest": binary_digest,
        "tool_status": row[0] if row else None,
        "manager_status": row[1] if row else None,
        "staging_leftovers": sum(path != version_dir for path in release_root.iterdir()) + int(
            link.with_name(link.name + ".next").is_symlink() or link.with_name(link.name + ".next").exists()
        ),
    }, [db.execute("SELECT id, node_id, package, status FROM tools WHERE node_id<>? OR package<>? ORDER BY id",
                   (node, package)).fetchall()]


def router(root, db, config):
    cluster = config["cluster_id"]
    routers = db.execute(
        "SELECT node_id FROM node_roles WHERE cluster_id=? AND role='router' AND status='active' ORDER BY node_id",
        (cluster,),
    ).fetchall()
    floors = config["package_floors"]
    installed = True
    versions = {}
    for package in ("caddy", "openssl"):
        query = command(root, "dpkg-query", "-W", "-f=${db:Status-Status} ${Version}", package)
        status, _, version = query.stdout.decode().partition(" ")
        versions[package] = version
        installed &= query.returncode == 0 and status == "installed" and (
            command(root, "dpkg", "--compare-versions", version, "ge", floors[package]).returncode == 0
        )
    artifact = root / config["artifact_path"].lstrip("/")
    neighbors = [db.execute(f"SELECT * FROM {table} ORDER BY id").fetchall() for table in ("firewall_rules", "routes")]
    for directory in ("etc/caddy", "etc/ufw", "etc/dnsmasq.d"):
        neighbors.append(tree(root / directory))
    return {
        "router_ids": [row[0] for row in routers],
        "packages_at_floor": installed,
        "package_versions": versions,
        "apt_indexes": sorted(path.name.split("_")[1] for path in (root / "var/lib/apt/lists").iterdir()
                              if path.name.startswith("fixture.test_") and "_Packages" in path.name),
        "artifact_digest": digest(artifact.read_bytes()) if artifact.is_file() else None,
    }, neighbors


def packages(root, db, config):
    def installed(package):
        query = command(root, "dpkg-query", "-W", "-f=${Status} ${Version}", package)
        return query.stdout.decode().strip()

    package = "orbit-proof-fixture"
    row = db.execute(
        """SELECT t.status, t.installed_version, t.owned FROM tools t
           JOIN tool_managers m ON m.id=t.tool_manager_id
           WHERE t.node_id=? AND t.package=? AND m.name='apt'""",
        (config["node_id"], package),
    ).fetchone()
    manager = db.execute("SELECT status FROM tool_managers WHERE node_id=? AND name='apt'",
                         (config["node_id"],)).fetchone()
    target = installed(package)
    neighbor = installed("orbit-proof-neighbor")
    conf = root / "opt/orbit-clients/proof-client/proof-fixture.conf"
    facts = {
        "package_state": target, "held_neighbor": neighbor == "hold ok installed 1.0.0",
        "membership": list(row) if row is not None else None,
        "manager_active": manager == ("active",),
        "conffile": conf.read_text().strip() if conf.is_file() else None,
        "staging_leftovers": len(list((root / "var/tmp").glob("apt-apply-*"))),
    }
    neighbors = [neighbor, tree(root / "etc/apt")]
    if config.get("oversized_plan"):
        neighbors.append(digest((root / "var/lib/dpkg/status").read_bytes()))
    return facts, neighbors


def observe(config, root, database):
    # A fixture must supply a live, private mount, never use the host root.
    if root == Path("/"):
        for path in ("/etc/apt", "/var/lib/dpkg", "/opt/orbit-clients", "/run"):
            if not Path(path).is_mount():
                raise ValueError("Missing target namespace mount")
        if not Path("/run/router-tool").is_dir():
            raise ValueError("Missing target namespace marker")
    elif not root.is_mount():
        raise ValueError("Target root is not an isolated mount")
    case = config["case"]
    node = config["node_id"]
    with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
        rows = db.execute(
            "SELECT id, state, status FROM operations WHERE kind=? AND node_id=? ORDER BY id", (case, node),
        ).fetchall()
        if len(rows) > 1:
            raise ValueError("Multiple operations in one proof leg")
        operation, owner = None, None
        if rows:
            identifier, raw_state, status = rows[0]
            state = json.loads(raw_state)
            operation = (identifier, state)
            if state.get("engine", {}).get("owner") == "rust":
                owner = "rust"
            elif state.get("swamp_run_id") and (status == "succeeded" or
                                                 ((config.get("oversized_plan") or config.get("release_scenario")) and status == "failed")):
                owner = "php"
        if case == "cluster.router_set":
            facts, neighbors = router(root, db, config)
            os_release = (root / "usr/lib/os-release").read_text().splitlines()
            cluster = db.execute("SELECT tld FROM clusters WHERE id=?", (config["cluster_id"],)).fetchone()
            candidate = db.execute(
                "SELECT 1 FROM nodes WHERE id=? AND cluster_id=? AND status='active' AND platform='linux' AND architecture='x86_64'",
                (node, config["cluster_id"]),
            ).fetchone()
            has_routes = db.execute("SELECT 1 FROM routes WHERE cluster_id=? LIMIT 1", (config["cluster_id"],)).fetchone()
            qualified = (cluster is not None and not cluster[0] and candidate is not None and not has_routes
                         and "ID=ubuntu" in os_release
                         and f"VERSION_CODENAME={config['ubuntu_codename']}" in os_release
                         and facts["packages_at_floor"] and facts["artifact_digest"] is None
                         and not facts["router_ids"])
        elif case in ("tool.install", "tool.remove", "tool.update", "tool.converge"):
            facts, neighbors = packages(root, db, config)
            qualified = facts["held_neighbor"] and facts["manager_active"] and (
                (facts["membership"] is None and not facts["package_state"]) if case == "tool.install"
                else (facts["membership"] == ["installed", "1.0.0", 1]
                      and facts["package_state"] == "install ok installed 1.0.0")
            )
        elif case == "tool.release":
            facts, neighbors = release(root, db, config, operation)
            qualified = (not facts["link_present"] and facts["staging_leftovers"] == 0
                         and facts["tool_status"] is None)
        elif case in ("tool.apt_repository_add", "tool.apt_repository_remove"):
            facts, neighbors = apt(root, db, config)
            brew = root / "home/linuxbrew/.linuxbrew"
            qualified = not (brew.exists() or brew.is_symlink()) and (
                facts["repository_status"] == "ready" and facts["publication_matches"]
                if case.endswith("_remove") else facts["repository_id"] is None and not facts["fixtures_present"]
            )
        else:
            raise ValueError("Unknown proof case")
    return {
        **facts, "qualified": not rows and qualified, "operation_owner": owner,
        "neighbors_digest": digest(json.dumps(neighbors, sort_keys=True).encode()),
    }


if __name__ == "__main__":
    try:
        config_path, target_path, db_path = map(Path, sys.argv[1:])
        print(json.dumps(observe(json.loads(config_path.read_text()), target_path, db_path)))
    except (AssertionError, OSError, ValueError, KeyError, IndexError, sqlite3.Error, subprocess.SubprocessError):
        sys.exit("Independent fixture observation failed")
