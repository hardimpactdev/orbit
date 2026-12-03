"""Split a curl --include response captured through one Incus stream."""
from pathlib import Path
import sys

capture = Path(sys.argv[1])
headers, separator, body = capture.read_bytes().partition(b"\r\n\r\n")
if not separator or not headers.startswith(b"HTTP/1.1 "):
    raise ValueError(f"Incomplete HTTP/1.1 response in {capture.name}")
capture.with_suffix(".headers").write_bytes(headers + separator)
capture.with_suffix(".json").write_bytes(body)
