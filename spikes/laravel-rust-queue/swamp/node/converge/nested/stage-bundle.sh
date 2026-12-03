#!/usr/bin/env bash
set -euo pipefail
source_dir=$1
bundle=$2
mkdir "$bundle"
# Match the files Swamp sends to a remote worker. The compiled behavior
# embeds its imports, while extensionFile resolves only declared assets.
python3 - "$source_dir" "$bundle" <<'PY'
import re
import shutil
import sys
from pathlib import Path

source, bundle = map(Path, sys.argv[1:])
manifest = (source / "manifest.yaml").read_text()
files = re.findall(r"^  - ([a-zA-Z0-9_./-]+)$", manifest.split("\nadditionalFiles:\n", 1)[1], re.M)
assert files and len(files) == len(set(files))
for name in files:
    assert not Path(name).is_absolute() and ".." not in Path(name).parts
    target = bundle / name
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source / name, target)
PY
write=extensions/behaviors/operations/ansible-input/write.ts
timeout 45 deno bundle --platform deno --no-lock "$source_dir/$write" --output "$bundle/$write"
