"""Project receipt fields to a stable line for CEL alongside the full native command output."""
import json
import sys

data = json.load(sys.stdin)
receipt = data["receipt"]
if data["transport"] == "core-read" and receipt["status"] == "output":
    item = data["result"]
    result = f'{item["name"]} {item["version"]} held={item["held"]}'
else:
    result = str(receipt.get("code", receipt.get("changes")))
print(f'{data["transport"]} {receipt["status"]} {result} repeat={receipt.get("repeat")}')
print(json.dumps(data, separators=(",", ":")))
