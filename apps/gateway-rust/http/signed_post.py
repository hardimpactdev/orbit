#!/usr/bin/env python3
"""Posts one body to a receiver, signed as HttpReleaseAlertWebhook signs (or with a wrong secret), and prints the
status; with --concurrent N, N identical requests at once, statuses printed sorted and comma-joined.

    signed_post.py <url> <secret> <body> [--bad-signature] [--concurrent N]
"""
import hashlib
import hmac
import sys
import time
import urllib.error
import urllib.request

url, secret, body = sys.argv[1], sys.argv[2].encode(), sys.argv[3].encode()
if "--bad-signature" in sys.argv:
    secret = b"not-the-secret"
ts = str(int(time.time()))
sig = "sha256=" + hmac.new(secret, ts.encode() + b"." + body, hashlib.sha256).hexdigest()
n = int(sys.argv[sys.argv.index("--concurrent") + 1]) if "--concurrent" in sys.argv else 1


def post():
    req = urllib.request.Request(url, data=body, method="POST", headers={"Content-Type": "application/json",
                                                                        "X-Orbit-Timestamp": ts, "X-Orbit-Signature": sig})
    try:
        return urllib.request.urlopen(req, timeout=10).status
    except urllib.error.HTTPError as e:
        return e.code


if n == 1:
    print(post())
else:
    import threading
    barrier, statuses = threading.Barrier(n), []

    def run():
        barrier.wait()
        statuses.append(post())

    threads = [threading.Thread(target=run) for _ in range(n)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    print(",".join(str(s) for s in sorted(statuses)))
