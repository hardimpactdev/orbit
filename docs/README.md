# Orbit Docs

This site covers Orbit. For Conn or a cross-product change, start at the [repository documentation index](../README.md#documentation).

## Pages

- `index.mdx`: Introduction and navigation hub
- `mission.mdx`: Why Orbit exists, goals, and design principles
- `concepts.mdx`: Core ideas: fleet, Gateway, nodes, roles, instances, and Operations
- `architecture.mdx`: Gateway, node agent, NATS, SSH node bootstrap, and roles
- `tech-stack.mdx`: Rust workspace crates, runtime tools, and checks
- `decisions.mdx`: Architecture decision record (ADR) lifecycle
- `api/` and `openapi.json`: Versioned HTTP API reference
- `flows/`: One Mermaid flow chart per operation (`<family>/<command>.mmd`). `flow.js` and `flow.css` draw the charts that pages place, from `flows-data.js`.

## Local preview

Run in `docs/` in a Linux feature Instance.

```bash
npx mint dev --port 5203
```

Validate content, links, and the OpenAPI specification:

```bash
python3 flows/build.py --check
npx mint validate
npx mint broken-links
```

## Flow charts

A chart is drawn and agreed before its operation is implemented. After editing a chart or its placement on a page, run from the repository root:

```bash
python3 docs/flows/build.py     # writes docs/flows-data.js
python3 docs/flows/check.py     # the data is current, the renderer draws every line, proofs name real charts
python3 -m unittest discover -s docs/flows
node --test docs/flows/render_test.mjs
```
