# WebSocket apps

Orbit gives each app a public connection key and a private signing secret. Instances attach one app at a time. The Gateway stores app credentials encrypted in SQLite. Create, rotate, and destroy advance the registry revision in the same transaction that changes the app.

## Live registry

The Gateway writes a KV entry per app in `orbit_websocket_apps`, sealed separately for each websocket node. A mutation succeeds after JetStream acknowledges it. The Gateway purges the value when destroying an app and includes the epoch and revision in the delete marker. It rebuilds the KV projection from SQLite at startup or on `websocket:sync`.

Only websocket agents can subscribe to `$KV.orbit_websocket_apps.>`. They get Core NATS access to their own `orbit.agent.<node>.websocket_apps` snapshot subject. The Gateway checks the role at request time, replies only to the same node’s inbox, and seals the reply to its key. Agents use no JetStream registry APIs.

```mermaid
sequenceDiagram
    participant G as Gateway
    participant K as JetStream KV
    participant A as Node agent
    participant R as Reverb
    A->>K: Subscribe to app updates
    A->>G: Request snapshot on startup or reconnect
    G-->>A: Sealed pages to the node's inbox
    A->>R: Atomically replace apps.json
    G->>K: Put a sealed app or purge the key
    K-->>A: Publish the new revision
    A->>R: Atomically replace apps.json
    R->>R: Load the new file in the server loop
```

The agent discards live revisions covered by the snapshot. It requests a fresh snapshot after a revision gap or epoch change. It writes the file in a root-only directory and renames the temporary file over `apps.json`. The container mounts the directory read-only.

## Instance listener and credentials

Caddy serves the private Instance listener and proxies requests to the Reverb container over loopback. The Gateway records the listener addresses when it configures the role. Attachments use those addresses without tracking the revision Reverb has loaded.

Rotation updates the public key and signing secret. The Gateway stores the new values for every attached Instance. Awake Instances receive an environment change and reload. An asleep, inactive, or offline development Instance is skipped during rollout and can sync its stored environment later.
