# Conn Docs

This site covers Conn Server, Desktop, iPhone and the shared Rust core. For Orbit or a cross-product change, start at the [repository documentation index](../../README.md#documentation).

## Structure

- `docs.json`: Mintlify theme, branding, and navigation (`Documentation`, `Flows`, `Reference`)
- `style.css`, `flow.css`, `flow.js`: Visual styling (matching Orbit's editorial typography and palette) and interactive sequence diagram renderer
- `flows/**/*.mmd`: Source Mermaid sequence diagrams with `%%>` per-step explanations
- `flows/build.py`: Generates `flows-data.js` from every `<div className="flow-at" data-chart="..."></div>` placement

## Local preview & validation

In a Linux feature Instance, start in `conn/` and regenerate the Conn chart data after editing a chart or placement.

```bash
python3 docs/flows/build.py
```

Preview the Conn site from `conn/`.

```bash
cd docs
npx mint dev --port 5204
```

From `conn/`, validate content and links for this site.

```bash
cd docs
npx mint validate
npx mint broken-links
```
