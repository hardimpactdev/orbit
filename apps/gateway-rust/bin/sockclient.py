#!/usr/bin/env python3
"""Raw client for alert:serve edge cases.

    sockclient.py <socket> idle <seconds>        connect, send nothing, hold the connection
    sockclient.py <socket> partial               send '{' without a newline, print the reply
    sockclient.py <socket> oversize              send 70 KiB without a newline, print the reply
"""
import socket
import sys
import time

path, mode = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(path)
if mode == "idle":
    print("connected", flush=True)
    time.sleep(float(sys.argv[3]))
    sys.exit(0)
s.settimeout(15)
started = time.time()
s.sendall(b"{" if mode == "partial" else b"x" * (70 * 1024))
reply = s.recv(200).decode().strip()
print(f"{reply} after {time.time() - started:.1f}s")
