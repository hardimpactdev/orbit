"""An application behind a Route, for one proof guest: origin.py PORT NAME

`/` answers NAME and forbids caching. Any other path counts its own requests and answers "NAME N", so a reply shows
whether the application was asked. Below /shared a reply may be kept for ten minutes, below /personal by nobody.
"""
import collections
import http.server
import os
import socket
import sys

PORT, NAME = int(sys.argv[1]), sys.argv[2]
COUNTS = collections.Counter()


class Origin(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = self.path.split('?')[0]
        COUNTS[path] += 1
        body = (NAME if path == '/' else f'{NAME} {COUNTS[path]}').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain')
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Cache-Control', 'public, s-maxage=600' if path.startswith('/shared') else
                         'private, max-age=600' if path.startswith('/personal') else 'no-store')
        self.end_headers()
        self.wfile.write(body)


if __name__ == '__main__':
    server = http.server.ThreadingHTTPServer(('127.0.0.1', PORT), Origin)
    if address := os.environ.get('NOTIFY_SOCKET'):
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.sendto(b'READY=1', '\0' + address[1:] if address.startswith('@') else address)
    server.serve_forever()
