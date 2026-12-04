"""Install the stock workflow and its named children in the disposable product repository."""
import re
import shutil
import sys
from pathlib import Path

case, source, destination = sys.argv[1:]
workflows = {}
for path in Path(source).glob("workflow-*.yaml"):
    source_text = path.read_text()
    name = re.search(r"(?m)^name: ([a-z0-9-]+)$", source_text)
    if name:
        workflows[name[1]] = (path, source_text)

pending = [{
    "cluster.router_set": "operation-cluster-router",
    "tool.apt_repository_add": "operation-tool-converge",
    "tool.apt_repository_remove": "operation-tool-converge",
    "tool.install": "operation-tool-write-209",
    "tool.update": "operation-tool-write-209",
    "tool.remove": "operation-tool-remove-209",
    "tool.converge": "operation-tool-converge",
    "tool.release": "operation-tool-release",
}[case]]
copied = set()
while pending:
    name = pending.pop()
    if name in copied:
        continue
    path, source_text = workflows[name]
    shutil.copyfile(path, Path(destination) / path.name)
    copied.add(name)
    pending.extend(re.findall(r"(?m)^\s*workflowIdOrName: ([a-z0-9-]+)$", source_text))
