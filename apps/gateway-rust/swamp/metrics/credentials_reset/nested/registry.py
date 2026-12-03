import http.server
import json
import shutil
import sys
from pathlib import Path

root = Path(sys.argv[1])
objects = {}
for path in root.glob('*/*/index.json'):
    repository = str(path.parent.relative_to(root))
    directory = path.parent
    tag = (directory / 'tag').read_text().strip()
    index_digest = (directory / 'index.digest').read_text().strip()
    platform_digest = (directory / 'platform.digest').read_text().strip()
    platform = directory / 'platform' / 'manifest.json'
    for ref, manifest, digest in (
        (tag, path, index_digest),
        (index_digest, path, index_digest),
        (platform_digest, platform, platform_digest),
    ):
        media_type = json.loads(manifest.read_text())['mediaType']
        objects[f'/v2/{repository}/manifests/{ref}'] = (manifest, media_type, digest)
    definition = json.loads(platform.read_text())
    for item in (definition['config'], *definition['layers']):
        digest = item['digest']
        blob = platform.parent / digest.removeprefix('sha256:')
        objects[f'/v2/{repository}/blobs/{digest}'] = (blob, 'application/octet-stream', digest)


class Registry(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.serve(body=True)

    def do_HEAD(self):
        self.serve(body=False)

    def serve(self, body):
        if self.path == '/v2/':
            self.send_response(200)
            self.send_header('Docker-Distribution-Api-Version', 'registry/2.0')
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        entry = objects.get(self.path)
        if entry is None:
            self.send_error(404)
            return
        path, media_type, digest = entry
        self.send_response(200)
        self.send_header('Content-Type', media_type)
        self.send_header('Docker-Content-Digest', digest)
        self.send_header('Content-Length', str(path.stat().st_size))
        self.end_headers()
        if body:
            with path.open('rb') as stream:
                shutil.copyfileobj(stream, self.wfile)


http.server.ThreadingHTTPServer(('127.0.0.1', 5000), Registry).serve_forever()
