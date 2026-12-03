"""Install the retained stock timer and its ordinary Run service in the private target."""
import datetime
import hashlib
import json
from pathlib import Path
import re
import sys
import uuid

directory, template = map(Path, sys.argv[1:])
units = json.loads(template.read_text())
utc = datetime.timezone.utc
calendar = (datetime.datetime.now(utc) + datetime.timedelta(days=7)).replace(microsecond=0)
fixture = {"calendar": calendar.strftime("%Y-%m-%d %H:%M:%S UTC"), "first_fire_epoch": int(calendar.timestamp()),
           "checkout": f"/home/orbit/{directory.name}-checkout"}
for role in ("schedule", "sibling"):
    fixture[role] = str(uuid.uuid4())
    fields = {"id": fixture[role], "calendar": fixture["calendar"], "user": "orbit",
              "group": (directory / "group").read_text().strip(),
              "working_directory": fixture["checkout"], "timeout_seconds": "30",
              "context": "host", "command_hash": hashlib.sha256(b"/bin/true").hexdigest()}
    for kind in ("timer", "service"):
        content = re.sub(r"\{\{([a-z_]+)\}\}", lambda m: fields[m[1]], units[kind])
        if kind == "service":
            content = content.replace("https://gateway.orbit/api/", "https://10.231.0.1:18443/api/")
        (directory / f"orbit-schedule-{fixture[role]}.{kind}").write_text(content)
(directory / "fixture.json").write_text(json.dumps(fixture) + "\n")
