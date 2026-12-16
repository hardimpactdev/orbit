#!/usr/bin/env node
// Minimal zero-dependency dev server for the Orbit flowchart renderer playground.
// Listens on 127.0.0.1:5173 (proxied by FrankenPHP under /__orbit/vite/),
// strips TypeScript types on the fly via Node 24, and pushes SSE reload events on file edits.
import { createServer } from 'node:http';
import { readFileSync, watch } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import { extname, normalize, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const PORT = Number(process.env.PORT || 5173);
const HOST = process.env.HOST || '127.0.0.1';
const BASE_PREFIX = '/__orbit/vite';

const playgroundDir = fileURLToPath(new URL('./', import.meta.url));
const srcDir = fileURLToPath(new URL('../src/', import.meta.url));
const installFlowPath = fileURLToPath(new URL('../../../docs/flows/tool/install.mmd', import.meta.url));

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.ts': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.json': 'application/json; charset=utf-8',
  '.mmd': 'text/plain; charset=utf-8',
};

const clients = new Set();

function broadcastReload(filename) {
  const payload = `event: reload\ndata: ${JSON.stringify({ file: filename, ts: Date.now() })}\n\n`;
  for (const res of clients) {
    try {
      res.write(payload);
    } catch {
      clients.delete(res);
    }
  }
}

let reloadTimer = null;
function scheduleReload(filename) {
  if (reloadTimer) clearTimeout(reloadTimer);
  reloadTimer = setTimeout(() => {
    reloadTimer = null;
    broadcastReload(filename);
  }, 80);
}

for (const dir of [srcDir, playgroundDir]) {
  try {
    watch(dir, { persistent: false }, (_eventType, filename) => {
      if (filename && !String(filename).endsWith('~')) {
        scheduleReload(String(filename));
      }
    });
  } catch (err) {
    console.warn(`File watcher unavailable for ${dir}:`, err.message);
  }
}

function safePath(rootDir, relPath) {
  const cleaned = normalize(relPath).replace(/^(\.\.(\/|\\|$))+/, '');
  const abs = resolve(rootDir, cleaned);
  if (!abs.startsWith(rootDir)) return null;
  return abs;
}

const server = createServer((req, res) => {
  const url = new URL(req.url || '/', `http://${req.headers.host || 'localhost'}`);
  let pathname = url.pathname;

  // Ensure /__orbit/vite (without trailing slash) redirects to /__orbit/vite/ so relative asset URLs resolve.
  if (pathname === BASE_PREFIX) {
    res.writeHead(302, { Location: `${BASE_PREFIX}/${url.search}` });
    res.end();
    return;
  }

  if (pathname.startsWith(`${BASE_PREFIX}/`)) {
    pathname = pathname.slice(BASE_PREFIX.length);
  }

  if (pathname === '/events') {
    res.writeHead(200, {
      'Content-Type': 'text/event-stream; charset=utf-8',
      'Cache-Control': 'no-cache, no-transform',
      Connection: 'keep-alive',
      'X-Accel-Buffering': 'no',
    });
    res.write(': connected\n\n');
    clients.add(res);
    const keepalive = setInterval(() => {
      try {
        res.write(': ping\n\n');
      } catch {
        clearInterval(keepalive);
        clients.delete(res);
      }
    }, 20000);
    req.on('close', () => {
      clearInterval(keepalive);
      clients.delete(res);
    });
    return;
  }

  if (pathname === '/' || pathname === '/index.html') {
    pathname = '/index.html';
  }

  let filePath = null;
  if (pathname === '/flows/tool/install.mmd') {
    filePath = installFlowPath;
  } else if (pathname.startsWith('/src/')) {
    filePath = safePath(srcDir, pathname.slice('/src/'.length));
  } else {
    filePath = safePath(playgroundDir, pathname.slice(1));
  }

  if (!filePath) {
    res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('Forbidden');
    return;
  }

  try {
    const raw = readFileSync(filePath, 'utf8');
    const ext = extname(filePath);
    const body = ext === '.ts' ? stripTypeScriptTypes(raw) : raw;
    res.writeHead(200, {
      'Content-Type': MIME[ext] || 'application/octet-stream',
      'Cache-Control': 'no-store',
    });
    res.end(body);
  } catch (err) {
    if (err && err.code === 'ENOENT') {
      res.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' });
      res.end('Not found');
      return;
    }
    res.writeHead(500, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end(`Server error: ${err instanceof Error ? err.message : String(err)}`);
  }
});

server.listen(PORT, HOST, () => {
  console.log(`Flowchart playground listening on http://${HOST}:${PORT}/ (proxied at ${BASE_PREFIX}/)`);
});
