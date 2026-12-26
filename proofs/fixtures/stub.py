"""A programmable HTTP service for one proof: it answers what its routes file says and counts what it was asked.
Standard library only.

ROUTES is a JSON object. A key is `METHOD /path?query`, `METHOD /path`, or `*` for everything else, the first that fits;
a value is `{"status": 200, "body": ..., "headers": {...}}`, where a string body goes out as it is. The file is read for
every request, so a proof can change an answer later. Without a fitting route the answer is 404.

`GET /__stub/requests` lists `{"method", "path"}` of every request, oldest first: no header, body or credential.

usage: stub.py PORT ROUTES
"""
import http.server
import json
import sys
import threading


def route(routes, method, path):
    for key in (f'{method} {path}', f"{method} {path.split('?', 1)[0]}", '*'):
        if key in routes:
            return routes[key]
    return {'status': 404, 'body': {'error': 'no route'}}


def handler(file, seen, lock):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_args):
            pass

        def respond(self):
            # A body the service never read would be taken for the next request on a kept connection.
            if self.headers.get('Transfer-Encoding'):
                self.close_connection = True
            self.rfile.read(int(self.headers.get('Content-Length') or 0))
            if self.path == '/__stub/requests':
                with lock:
                    answer = {'body': {'requests': list(seen)}}
            else:
                with lock:
                    seen.append({'method': self.command, 'path': self.path})
                with open(file, encoding='utf-8') as routes:
                    answer = route(json.load(routes), self.command, self.path)
            body = answer.get('body', {})
            data = (body if isinstance(body, str) else json.dumps(body)).encode()
            self.send_response(answer.get('status', 200))
            for name, value in {'Content-Type': 'application/json', **answer.get('headers', {})}.items():
                self.send_header(name, value)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            if self.command != 'HEAD':
                self.wfile.write(data)

        do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = respond

    return Handler


if __name__ == '__main__':
    http.server.ThreadingHTTPServer(('0.0.0.0', int(sys.argv[1])), handler(sys.argv[2], [], threading.Lock())).serve_forever()
