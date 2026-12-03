#!/usr/bin/env python3
"""A producer stand-in for the lost-acknowledgement case: on a Unix socket, read one complete line per connection, log
it, and close without replying, as if alert:serve had died after receiving the alert. It dispatches nothing.

    fake_producer.py <socket-path> <log>
"""
import os
import socket
import sys

path, log = sys.argv[1], sys.argv[2]
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
server.bind(path)
os.chmod(path, 0o600)
server.listen(4)
while True:
    conn, _ = server.accept()
    data = b""
    while not data.endswith(b"\n"):
        chunk = conn.recv(65536)
        if not chunk:
            break
        data += chunk
    with open(log, "ab") as f:
        f.write(data if data.endswith(b"\n") else data + b"\n")
    conn.close()
