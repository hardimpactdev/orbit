# WebSocket apps

Orbit gives each app a public connection key and a private signing secret. Instances attach one app at a time. The Hub stores app credentials encrypted in SQLite. Create, rotate, and destroy advance the registry revision in the same transaction that changes the app.

## Live registry

The Hub's records are the only registry. After it commits a change of an app, it sends each websocket node a notice. The node then asks for all apps. It also asks when it connects and when the Hub comes back, so a missed notice costs nothing. The Hub answers only a node that holds the `websocket` role at that moment.

```mermaid
sequenceDiagram
    participant G as Hub
    participant A as Node agent
    participant R as Reverb
    G-->>A: Notice that the apps changed
    A->>G: Ask for all apps
    G-->>A: Every app with the registry revision
    A->>R: Atomically replace apps.json
    R->>R: Load the new file in the server loop
```

The agent writes the file in a root-only directory and renames the temporary file over `apps.json`. The container mounts the directory read-only.

## Instance listener and credentials

Caddy serves the private Instance listener and proxies requests to the Reverb container over loopback. The Hub records the listener addresses when it configures the role. Attachments use those addresses without tracking the revision Reverb has loaded.

Rotation updates the public key and signing secret. The Hub stores the new values for every attached Instance. Awake Instances receive an environment change and reload. An asleep, inactive, or offline development Instance is skipped during rollout and can sync its stored environment later.
