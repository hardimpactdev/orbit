#!/usr/bin/env python3
"""Memory of a process tree (KiB), summed PSS and RSS.

    pss.py <root-pid> <out.json> [interval]   sample until the root exits: peak (includes startup) and the median
                                              over samples at the most common process count (steady state)
    pss.py --once <root-pid>                  one sample now, printed as JSON
"""
import json
import os
import statistics
import sys
import time


def tree(root):
    kids = {}
    for p in os.listdir("/proc"):
        if p.isdigit():
            try:
                ppid = int(open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()[1])
                kids.setdefault(ppid, []).append(int(p))
            except (OSError, IndexError):
                pass
    out, todo = [], [root]
    while todo:
        pid = todo.pop()
        out.append(pid)
        todo.extend(kids.get(pid, []))
    return out


def sample(root):
    pss = rss = n = 0
    for pid in tree(root):
        try:
            vals = {}
            for line in open(f"/proc/{pid}/smaps_rollup"):
                k, _, rest = line.partition(":")
                if k in ("Rss", "Pss"):
                    vals[k] = int(rest.split()[0])
            pss, rss, n = pss + vals.get("Pss", 0), rss + vals.get("Rss", 0), n + 1
        except (OSError, ValueError):
            pass
    return {"pss_kib": pss, "rss_kib": rss, "procs": n}


if sys.argv[1] == "--once":
    print(json.dumps(sample(int(sys.argv[2]))))
    sys.exit(0)

root, out = int(sys.argv[1]), sys.argv[2]
interval = float(sys.argv[3]) if len(sys.argv) > 3 else 0.05
samples = []
while os.path.exists(f"/proc/{root}"):
    s = sample(root)
    if s["procs"]:
        samples.append(s)
    time.sleep(interval)
# Steady state: samples at the most common process count (wrappers come and go around startup and shutdown).
full = statistics.mode(s["procs"] for s in samples) if samples else 0
steady = [s for s in samples if s["procs"] == full]
json.dump({
    "peak_incl_startup": {k: max((s[k] for s in samples), default=0) for k in ("pss_kib", "rss_kib", "procs")},
    "steady_median": {k: int(statistics.median(s[k] for s in steady)) if steady else 0 for k in ("pss_kib", "rss_kib")},
    "steady_samples": len(steady), "procs": full,
}, open(out, "w"))
