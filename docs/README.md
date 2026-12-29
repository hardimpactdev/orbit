# Orbit Docs

This site covers Orbit. For Conn or a cross-product change, start at the [repository documentation index](../README.md#documentation).

## Pages

- `index.mdx`: Introduction and navigation hub
- `mission.mdx`: Why Orbit exists, goals, and design principles
- `concepts.mdx`: Core ideas: fleet, Hub, nodes, roles, instances, and Operations
- `architecture.mdx`: The system map: the components, the main flow, and where each subsystem is described. Change it only when a subsystem comes, goes, or connects differently
- `architecture/`: One page per subsystem: `hub`, `node-agent`, `messages` (NATS and the message bus), `nodes` (bootstrap and roles), `node-firewall`, and `firewall-access`. Put a feature's details there, or on the subsystem's page under `concepts/`
- `tech-stack.mdx`: Rust workspace crates, runtime tools, and checks
- `decisions.mdx`: Architecture decision record (ADR) lifecycle
- `api/` and `openapi.json`: Versioned HTTP API reference
- `flows/`: One Mermaid flow chart per operation (`<family>/<command>.mmd`). `flow.js` and `flow.css` draw the charts that pages place, from `flows-data/<family>/<command>.js`, one generated script per chart. Commit the generated scripts with the charts. The hosted site does not serve `.mmd` files, though `mint dev` does, so a page cannot fetch a chart's source. Mintlify loads them in any order, and each script adds its charts to the page.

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

## OpenAPI document

`openapi.json` is the one copy of the Hub's API document. The Hub serves these bytes. Most of it is written by hand. The exporter in `contracts/hub-openapi` writes two kinds of slot from Rust definitions in `contracts/hub-shared-operations` and `contracts/hub-operations`:

- the operations defined there, each marked with `x-orbit-http-only`: the four Conn reads (`conn:environment:session`, `operation:show`, `instance:wake` and `conn:me`) in `hub-shared-operations`, and the Hub's own (`instance:resolve`, `project:destination:resolve`, `remote-control:token`, `remote-control:node-token`, `devices:node-token` and `devices:node-list`) in `hub-operations`
- the component schemas derived from wire types (`ConnHeldSession`, `ConnMe`, `Operation`, `OperationEnvelope`, `OperationStatus`, `ErrorResponse` and `KernelObservation`). The hand-written `Node` and `NodeMaintenanceReceipt` schemas both reference `KernelObservation`.

`"x-orbit-http-only": false` means only that the route is not reserved for HTTP callers; `instance:wake` and `conn:me` are also MCP tools. It exposes nothing to a Conn panel: the [TypeScript bridge](../contracts/typescript/README.md) exports reads it lists by name, at present `operation:show` alone.

Edit those in Rust, never in this file. The exporter replaces a hand edit there, and `--check` reports it as drift. Every other path and component is still edited here. Run from `contracts/` after changing either side:

```bash
cargo run --locked -p orbit-hub-openapi -- --write   # rewrites the owned slots of docs/openapi.json
cargo run --locked -p orbit-hub-openapi -- --check   # fails, listing JSON pointers, unless the file is the exporter's output
```

The exporter works offline and reads no Hub. It refuses an owned route the document lacks, a route defined twice, an owned `operationId` in another slot, a leftover derived operation, a path no operation owns, a missing component and a `$ref` that does not resolve.

## Flow charts

A chart is drawn and agreed before its operation is implemented. After editing a chart or its placement on a page, run from the repository root:

```bash
python3 docs/flows/build.py     # writes docs/flows-data/<family>/<command>.js and removes stale scripts
python3 docs/flows/check.py     # the data is current, the renderer draws every line, proofs name real charts
python3 -m unittest discover -s docs/flows
node --test docs/flows/render_test.mjs
```
