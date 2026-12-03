"""Feed the same report bytes to the stock reducer and the candidate CLI."""

import base64
import hashlib
import json
import subprocess

COMMAND = "node:list"
FILE = "swamp/proof/node/list.cases.yaml"
BATCH = "fresh-fleet"
PASSED = {"id": "recorded-nodes", "verdict": "passed", "secs": 1.25}
FAILED = {"id": "recorded-nodes", "verdict": "failed", "secs": 2, "cause": "infrastructure",
          "calls": [{"run": COMMAND, "exit": 1, "stderr": "fixture"}]}
AGENT = {"batch": BATCH, "agent": {"commit": "a" * 40, "executor_sha256": "b" * 64,
                                    "version": "fixture", "source": "pin"}}
RESET = {"batch": BATCH, "reset": {"reset_seconds": 0.125}}


def invoke(command, request):
    reply = subprocess.run(command, input=json.dumps(request), text=True, capture_output=True,
                           check=True, timeout=20)
    return json.loads(reply.stdout)


def compare(evaluator, report, **fields):
    request = {"operation": 123, "run": "fixture-run", **fields,
               "report_base64": base64.b64encode(report).decode("ascii")}
    stock = invoke(["php", "stock.php", evaluator], request)
    rust = invoke(["./rust-gateway", evaluator], request)
    expected = {"operation": request["operation"], "run": request["run"], "verdict": stock}
    if "parent" in request:
        expected.update(parent=request["parent"], report_sha256=hashlib.sha256(report).hexdigest())
    if rust != expected:
        raise AssertionError(f"{evaluator}: outputs differ for {hashlib.sha256(report).hexdigest()}")
    print(json.dumps({"command": evaluator, "report_sha256": hashlib.sha256(report).hexdigest(),
                      "case_count": len(stock["cases"]), "matched": True}))


def report(*rows, prefix=""):
    return "".join(prefix + json.dumps(row) + "\n" for row in rows).encode()


def main():
    for status, content in (
        ("succeeded", report(AGENT, RESET, PASSED)),
        ("failed", report(AGENT, PASSED)),
        ("succeeded", report(PASSED)),
        ("succeeded", report(AGENT, FAILED)),
        ("failed", b"malformed\n"),
        ("interrupted", report(AGENT, FAILED)),
    ):
        compare("proof:verify-report", content, command=COMMAND, file=FILE, native_status=status)

    compare("proof:verify-report", report(AGENT, PASSED), command=COMMAND, file=FILE,
            native_status="interrupted", native_error_code="fixture interruption")

    assignments = [{"command": COMMAND, "file": FILE, "batch": BATCH, "cases": [PASSED["id"]]}]
    prefix = f"{COMMAND}\t{FILE}\t{BATCH}\t"
    for content in (
        report(AGENT, RESET, PASSED, prefix=prefix),
        report(FAILED, prefix=prefix),
        report(PASSED, PASSED, prefix=prefix),
        report(PASSED, prefix=prefix.replace(BATCH, "unassigned")),
        b"",
    ):
        compare("proof:command-report", content, parent=100, assignments=assignments)
    print("proof_report_component_parity=passed")


if __name__ == "__main__":
    main()
