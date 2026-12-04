#!/usr/bin/env python3
"""Sends one payload line to alert:serve from <n> connections at once (a duplicate dispatch of one origin), and appends
one JSON line per send, with the producer's reply, to <log>.

    send_lines.py <socket> <payload-json> <n> <log>
"""
import json
import socket
import sys
import threading
import time

path, payload, n, log = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
request_id = json.loads(payload)["request_id"]
barrier = threading.Barrier(n)
replies = []


def send():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(path)
    barrier.wait()
    s.sendall(payload.encode() + b"\n")
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(1024)
        if not chunk:
            break
        data += chunk
    replies.append(data.decode().strip())
    s.close()


threads = [threading.Thread(target=send) for _ in range(n)]
for t in threads:
    t.start()
for t in threads:
    t.join()
with open(log, "a") as f:
    for reply in replies:
        f.write(json.dumps({"request_id": request_id, "reply": reply, "at": time.time()}) + "\n")
print(",".join(replies))
