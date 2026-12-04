"""Pin the fixture artifacts in each archived checkout and describe expected effects."""
import hashlib
import json
import sys
from pathlib import Path


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


base = Path(sys.argv[1])
case, owner = sys.argv[2:4]
oversized = sys.argv[4:] == ["oversized-plan"]
if oversized:
    (base / "oversized-plan").touch()
public = base / "public"
deb, = public.glob("caddy_*_linux_amd64.deb")
release = public / "proof-client-1.0.0.tar.gz"
upstream = "https://fixture.test"
recipe_path = base / "source/apps/gateway/resources/machine-software/core.yaml"
recipe = json.loads(recipe_path.read_text())
recipe["tools"]["caddy"]["artifacts"]["amd64"]["url"] = f"{upstream}/{deb.name}"
recipe["artifact_mirror"] = upstream
recipe["instances"]["agent"]["proof-client"] = {
    "node_only": True, "version": "1.0.0", "bin": {"proof-client": "proof-client"},
    "artifacts": {"amd64": {"url": f"{upstream}/{release.name}", "sha256": sha(release)}},
}
recipe_path.write_text(json.dumps(recipe))
(base / "case").write_text(case)
(base / "config.json").write_text(json.dumps({
    "case": case, "owner": owner,
    "release_scenario": (base / "release-scenario").read_text().strip() if (base / "release-scenario").exists() else None, "oversized_plan": oversized, "url": "https://127.0.0.2", "node_id": 1, "cluster_id": 1,
    "ubuntu_codename": "resolute", "artifact_path": f"/var/cache/apt/archives/{deb.name}",
    "artifact_digest": sha(deb), "package_floors": {"caddy": "2.9.0", "openssl": "3.5.0"},
    "name": "proof", "repository_id": 1, "keyring_digest": sha(public / "repository.gpg"),
    "fixture_package": "orbit-proof-fixture", "index_prefixes": ["fixture.test_apt_"],
    "definition": {"uris": [f"{upstream}/apt"], "suites": ["resolute"], "components": ["main"],
                   "signing_key": {"url": f"{upstream}/repository.gpg",
                                   "fingerprint": (base / "apt-fingerprint").read_text().strip()}},
    "package": "proof-client", "version": "1.0.0",
    "binary_digest": (base / "release-binary-sha256").read_text().strip(),
    "release": {"root": "/opt/orbit-clients/proof-client", "source": "proof-client",
                "link": "/opt/orbit-clients/bin/proof-client"},
}))
