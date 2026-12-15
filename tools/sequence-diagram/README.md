# Sequence diagrams

The TypeScript modules parse the sequence syntax in the Orbit and Conn charts,
draw inline SVG and build the interactive step panel. The browser bundle and
stylesheet need no external runtime, fonts or icon files.

Run these commands from the repository root with Node 24. Use TypeScript 5.9
for the separate type check.

```sh
node tools/sequence-diagram/build.mjs
node tools/sequence-diagram/build.mjs --check
tsc -p tools/sequence-diagram
node --test docs/flows/render_test.mjs
```

Edit the sources in `src/`. The builder strips types and joins modules in
dependency order. Keep runtime imports to single-line named imports from
these modules. Commit both generated files, `docs/sequence-diagram.js` and
`docs/flow.css`. The Orbit adapter in `docs/flow.js` mounts the charts from
`window.orbitFlows`. Chart data stays with the site that owns it.

The Orbit docs job compares both assets with a fresh build and renders every
Orbit and Conn source, including charts without a page placement.
