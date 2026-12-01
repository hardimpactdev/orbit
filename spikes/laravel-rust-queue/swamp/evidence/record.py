#!/usr/bin/env python3
"""Writes the portable case records of one native batch from Swamp's own run records (`swamp workflow history get <run>
--json`). It runs nothing and judges nothing. Each case's verdict is the native assert step's own `assertResult`, its
expected value is that assert's `expr`, and its observed values are the stdout of the steps the expr reads.

    record.py --proof-commit SHA --binary-commit SHA --chart-blob BLOB --scope TEXT --host HOST
              [--parent RUN.json --parent-exit N] [--negative RUN.json --negative-exit N] RUN.json... > batch.json

A batch is the case runs given; a parent run is recorded only when one started them (batch b1's retired fw-proof-all).

Observed values are the producing steps' full stdout, untruncated.
"""
import argparse
import json
import re

# The canonical case ids, by workflow and job.
CASES = {
    ("fw-proof-reference", "allow-http"): "allow-http",
    ("fw-proof-node", "executor-offline"): "executor-offline",
    ("fw-proof-node", "inactive-firewall"): "inactive-firewall",
    **{("fw-proof-admission", c): c for c in ["retry-key", "changed-input", "repeat-rule", "protected-ssh", "invalid-input",
                                              "malformed-key", "unsupported-node", "missing-grant", "conflicting-rule",
                                              "overlapping-rule", "busy-node"]},
    **{("fw-proof-recovery", f"D{i}"): f"D{i}" for i in range(1, 8)},
}


def stdout(step):
    for artifact in step.get("dataArtifacts") or []:
        out = (artifact.get("attributes") or {}).get("stdout")
        if out is not None:
            return out
    return None


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--proof-commit", required=True)
    p.add_argument("--binary-commit", required=True)
    p.add_argument("--parent")
    p.add_argument("--parent-exit", type=int)
    p.add_argument("--negative")
    p.add_argument("--negative-exit", type=int)
    p.add_argument("--chart-blob", required=True)
    p.add_argument("--scope", required=True)
    p.add_argument("--host", required=True)
    p.add_argument("runs", nargs="+")
    a = p.parse_args()
    records = []
    for path in a.runs:
        run = json.load(open(path))
        for job in run["jobs"]:
            case = CASES.get((run["workflowName"], job["name"]))
            if not case:
                continue
            steps = {s["name"]: s for s in job["steps"]}
            verdicts = []
            for s in job["steps"]:
                result = s.get("assertResult")
                if not result:
                    continue
                reads = sorted(set(re.findall(r'steps\["([^"]+)"\]|steps\.([A-Za-z_][A-Za-z0-9_]*)', result["expr"])) - {("", "")})
                names = [x or y for x, y in reads]
                verdicts.append({"step": s["name"], "status": s["status"], "passed": result["passed"], "expected": result["expr"],
                                 "observed": {n: stdout(steps[n]) for n in names if n in steps}})
            records.append({
                "case": case, "status": "passed" if job["status"] == "succeeded" and verdicts and all(v["passed"] for v in verdicts) else "failed",
                "workflowId": run["workflowId"], "workflowName": run["workflowName"], "runId": run["id"],
                "parentRun": run.get("parentRun"), "job": job["name"], "startedAt": run["startedAt"], "completedAt": run["completedAt"],
                "inputs": run.get("inputs"), "job_status": job["status"],
                "step_statuses": {s["name"]: s["status"] for s in job["steps"]}, "verdicts": verdicts,
                "proof_commit": a.proof_commit, "binary_build_commit": a.binary_commit, "chart": {"path": "docs/cli/firewall/allow.mmd", "blob": a.chart_blob}, "scope": a.scope,
                "locator": {"host": a.host, "run_record": run["path"], "history": f"swamp workflow history get {run['id']} --json"},
            })
    order = list(dict.fromkeys(CASES.values()))
    records.sort(key=lambda r: order.index(r["case"]))
    def summary(path, exit_code):
        run = json.load(open(path))
        return {"workflowId": run["workflowId"], "workflowName": run["workflowName"], "runId": run["id"], "status": run["status"],
                "cli_exit": exit_code, "inputs": run.get("inputs"), "startedAt": run["startedAt"], "completedAt": run["completedAt"],
                "jobs": {j["name"]: {"status": j["status"], "steps": {s["name"]: s["status"] for s in j["steps"]},
                                     "failed_asserts": [{"step": s["name"], "expected": s["assertResult"]["expr"]} for s in j["steps"]
                                                        if s.get("assertResult") and not s["assertResult"]["passed"]]} for j in run["jobs"]},
                "locator": {"host": a.host, "run_record": run["path"], "history": f"swamp workflow history get {run['id']} --json"}}

    out = {"format": "fw-proof-native-case-records/2", "proof_commit": a.proof_commit, "binary_build_commit": a.binary_commit,
           "chart": {"path": "docs/cli/firewall/allow.mmd", "revision": 2, "blob": a.chart_blob}, "scope": a.scope,
           "cases": len(records), "records": records}
    if a.parent:
        out["parent"] = summary(a.parent, a.parent_exit)
    if a.negative:
        out["negative_run"] = summary(a.negative, a.negative_exit)
    print(json.dumps(out, indent=1))


main()
