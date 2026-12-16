# Sequence and flowchart diagrams

The TypeScript modules parse the sequence syntax in the Orbit and Conn charts
and Mermaid flowcharts (including 53 named shapes), lay them out, draw inline
SVG and build the interactive step panel for sequence charts. The browser
bundle (`docs/sequence-diagram.js`) and shared stylesheet (`docs/flow.css`,
combining `src/flow.css` and `src/flowchart.css`) need no external runtime,
fonts or icon files.

Run these commands from the repository root with Node 24. Use TypeScript 5.9
for the separate type check.

```sh
node tools/sequence-diagram/build.mjs
node tools/sequence-diagram/build.mjs --check
tsc -p tools/sequence-diagram
node --test docs/flows/render_test.mjs
node --test tools/sequence-diagram/test/flowchart.test.mjs
```

To inspect flowcharts interactively during development, run the zero-dependency
playground server (defaults to `http://127.0.0.1:5173/`, also accepts requests
under `/__orbit/vite/`):

```sh
node tools/sequence-diagram/playground/server.mjs
```

The playground is a dev-only page and is not part of the generated bundle.

Edit the sources in `src/`. The builder strips types and joins modules in
dependency order. Keep runtime imports to single-line named imports from
these modules. Commit both generated files, `docs/sequence-diagram.js` and
`docs/flow.css`. The Orbit adapter in `docs/flow.js` mounts the charts from
`window.orbitFlows`. Chart data stays with the site that owns it.

The Orbit docs job compares both assets with a fresh build and renders every
Orbit and Conn source, including charts without a page placement.
