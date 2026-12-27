// The project id the engine derives for a folder (`conn-engine` `project_id`: FNV-1a 64 of the
// path, as `project:<16 hex>`). An MCP client outside a Conn thread names it to launch a thread
// bound to that folder when no project row exists, as Orbit's Orbit Agent does (7D-8d).

/** @param {string} root the folder as the server sees it */
export function projectIdFor(root) {
  let hash = 0xcbf29ce484222325n;
  for (const byte of new TextEncoder().encode(root)) {
    hash ^= BigInt(byte);
    hash = (hash * 0x100000001b3n) & 0xffffffffffffffffn;
  }
  return `project:${hash.toString(16).padStart(16, "0")}`;
}
