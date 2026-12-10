# Orbit Docs

Mintlify documentation site for Orbit.

## Pages

- `index.mdx`: Introduction and navigation hub
- `mission.mdx`: Why Orbit exists, goals, and design principles
- `concepts.mdx`: Core ideas: fleet, Gateway, nodes, roles, instances, and Operations
- `architecture.mdx`: Gateway, node agent, NATS, SSH node bootstrap, and roles
- `tech-stack.mdx`: Rust workspace crates, runtime tools, and checks
- `decisions.mdx`: Architecture decision record (ADR) lifecycle
- `api/` and `openapi.json`: Versioned HTTP API reference

## Local preview

Run from `docs/`:

```bash
npx mint dev --port 5203
```

Validate content, links, and the OpenAPI specification:

```bash
python3 flows/build.py --check
npx mint validate
npx mint broken-links
```
