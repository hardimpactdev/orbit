# Sequence and flowchart diagrams

The TypeScript modules parse the sequence syntax in the Orbit and Conn charts
and Mermaid flowcharts (including 53 named shapes), lay them out, draw inline
SVG and build the interactive step panel for sequence charts. The generated
browser bundles and stylesheets need no external runtime, fonts or icon files.

`build.mjs` produces two standalone targets:

- **Docs (sequence only):** `docs/sequence-diagram.js` and `docs/flow.css`,
  built from the four sequence modules (`icons`, `parser`, `renderer`, `panel`)
  and `src/flow.css`, with a byte-identical copy in `conn/docs/` so each site
  deploys on its own. Mintlify loads every `.js` file under a site's folder on
  every page, so flowchart code stays out of both.
- **Full (sequence + flowchart):** `tools/sequence-diagram/dist/diagram.js` and
  `tools/sequence-diagram/dist/diagram.css`, adding the five flowchart modules
  (`flowchart-shapes`, `flowchart-parser`, `flowchart-routing`,
  `flowchart-layout`, `flowchart-renderer`) and `src/flowchart.css`. It exposes
  `parseFlowchart`, `renderFlowchartSvg` and `FLOWCHART_LIMITS` on
  `globalThis.OrbitSequenceDiagram` alongside the sequence API.

Thrown `Error` messages from `parseFlowchart` and `renderFlowchartSvg` (and the
sequence `parse` and `renderSvg` functions) are plain text and may repeat
untrusted source text verbatim (for example an unknown curve name). Insert
error messages as text (such as `textContent`), never as HTML.

Run these commands from the repository root with Node 24. Use TypeScript 5.9
for the separate type check.

```sh
node tools/sequence-diagram/build.mjs
node tools/sequence-diagram/build.mjs --check
tsc -p tools/sequence-diagram
node --test docs/flows/render_test.mjs
node --test tools/sequence-diagram/test/conn-site.test.mjs
node --test tools/sequence-diagram/test/flowchart.test.mjs
```

To inspect flowcharts interactively during development, run the zero-dependency
playground server (defaults to `http://127.0.0.1:5173/`, also accepts requests
under `/__orbit/vite/`):

```sh
node tools/sequence-diagram/playground/server.mjs
```

The playground is a dev-only page and is not part of either generated bundle.

Edit the sources in `src/`. The builder strips types and joins modules in
dependency order. Keep runtime imports to single-line named imports from
these modules. Commit the generated files for every target
(`docs/sequence-diagram.js`, `docs/flow.css`, `conn/docs/sequence-diagram.js`,
`conn/docs/flow.css`, `tools/sequence-diagram/dist/diagram.js` and
`tools/sequence-diagram/dist/diagram.css`). The Orbit adapter in `docs/flow.js`
mounts the charts from `window.orbitFlows` and the Conn adapter in
`conn/docs/flow.js` mounts them from `window.connFlows`. Chart data stays with
the site that owns it.

The Orbit docs job compares every target with a fresh build, renders every
Orbit and Conn source, including charts without a page placement, and runs both
site adapters. The Conn docs job checks the targets and runs the Conn adapter.
