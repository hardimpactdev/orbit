// A Mermaid file's chart in the Files panel: the page GPUI `conn-panel-files/src/mermaid.rs` gives its
// isolated surface, with Conn's own renderer and canvas, in a frame. It reports its zoom level; the
// panel's controls drive it through the ref.
import { useEffect, useImperativeHandle, useMemo, useRef, useState, useSyncExternalStore, type Ref } from "react";

const load = async () => {
  const [renderer, style, canvas, canvasStyle] = await Promise.all([
    import("../../../../../apps/gpui/crates/conn-panel-files/assets/diagram.js?raw"),
    import("../../../../../apps/gpui/crates/conn-panel-files/assets/diagram.css?raw"),
    import("../../../../../apps/gpui/crates/conn-panel-files/assets/mermaid-canvas.js?raw"),
    import("../../../../../apps/gpui/crates/conn-panel-files/assets/mermaid-canvas.css?raw"),
  ]);
  return { renderer: renderer.default, style: style.default, canvas: canvas.default, canvasStyle: canvasStyle.default };
};
type Assets = Awaited<ReturnType<typeof load>>;

/** What a chart says about itself in its `%%` lines; without a kind it goes by its file's name. */
export function chartTitle(path: string, source: string) {
  const line = (name: string) => new RegExp(`^\\s*%%\\s*${name}:\\s*(.+?)\\s*$`, "m").exec(source)?.[1];
  const status = /%%\s*status:\s*(reviewed|draft)\b/.exec(source)?.[1];
  return { kind: line("kind") ?? path.split("/").at(-1)!.replace(/\.[^.]+$/, ""), status };
}

function page(path: string, source: string, dark: boolean, assets: Assets) {
  const [name = "", family] = path.replace(/\.[^.]+$/, "").split("/").reverse();
  const first = source.split("\n").map((line) => line.trim()).find((line) => line && !line.startsWith("%%")) ?? "";
  const data = {
    key: family ? `${family}/${name}` : name,
    kind: chartTitle(path, source).kind,
    src: source,
    diagram: first === "sequenceDiagram" ? "sequence" : /^(flowchart|graph)(\s|;|$)/.test(first) ? "flowchart" : null,
    unsupported: "Conn previews Mermaid sequenceDiagram and flowchart files.",
    // The top clears the buttons that float over the chart.
    inset: { top: 44, edge: 12 },
    interactive: true,
    reportHeight: false,
  };
  const pins = getComputedStyle(document.querySelector(".desktop")!);
  const token = (value: string) => pins.getPropertyValue(value);
  return `<!doctype html><html class="${dark ? "dark" : ""}"><head><meta charset="utf-8"><style>${assets.style}
${assets.canvasStyle}
:root {--pin:${token("--native-messageAction")};--pin-fg:${token("--native-messageActionForeground")};--pin-ring:${token("--native-canvas")};--pin-card:${token("--native-surfaceOverlay")};--pin-card-fg:${token("--native-text")}}
</style></head><body><main class="flow-at"></main><script>${assets.renderer}</script><script>
const {key, kind, src, diagram, unsupported, inset, interactive, reportHeight} = ${JSON.stringify(data).replaceAll("<", "\\u003c")};
const send = message => parent.postMessage({mermaid: message}, '*');
const host = document.querySelector('.flow-at');
host.dataset.chart = key;
function chart(api) {
  if (diagram === 'sequence') return api.createChart(kind, src);
  if (diagram !== 'flowchart') throw new Error(unsupported);
  const {svg} = api.renderFlowchartSvg(src);
  const doc = document.createElement('div');
  doc.className = 'flow-doc not-prose';
  const view = document.createElement('div');
  view.className = 'flow flow-inline';
  view.innerHTML = svg;
  doc.append(view);
  return doc;
}
try {
  host.append(chart(globalThis.OrbitSequenceDiagram));
  ${assets.canvas}
} catch (error) {
  host.textContent = 'Cannot render this diagram. ' + error.message;
  send({error: String(error.message)});
}
</script></body></html>`;
}

/** The desktop's appearance; the page has its own colours for each. */
function subscribe(changed: () => void) {
  const observer = new MutationObserver(changed);
  observer.observe(document.body, { subtree: true, attributeFilter: ["data-theme"] });
  return () => observer.disconnect();
}
const isDark = () => document.querySelector<HTMLElement>(".desktop")?.dataset.theme !== "light";

export interface ChartControls {
  zoomIn: () => void;
  zoomOut: () => void;
  fit: () => void;
  setAnnotating: (on: boolean) => void;
}

export function MermaidChart({
  path,
  source,
  onZoom,
  ref,
}: {
  path: string;
  source: string;
  /** The zoom level in percent, from the first drawing on. */
  onZoom: (percent: number) => void;
  ref: Ref<ChartControls>;
}) {
  const dark = useSyncExternalStore(subscribe, isDark);
  const [assets, setAssets] = useState<Assets>();
  const frame = useRef<HTMLIFrameElement>(null);
  useEffect(() => {
    let gone = false;
    void load().then((loaded) => !gone && setAssets(loaded));
    return () => {
      gone = true;
    };
  }, []);
  useEffect(() => {
    const read = (event: MessageEvent<{ mermaid?: { zoom?: number } }>) => {
      if (event.source === frame.current?.contentWindow && event.data.mermaid?.zoom) onZoom(event.data.mermaid.zoom);
    };
    window.addEventListener("message", read);
    return () => window.removeEventListener("message", read);
  }, [onZoom]);
  const canvas = () => (frame.current?.contentWindow as { __connCanvas?: ChartControls } | null | undefined)?.__connCanvas;
  useImperativeHandle(ref, () => ({
    zoomIn: () => canvas()?.zoomIn(),
    zoomOut: () => canvas()?.zoomOut(),
    fit: () => canvas()?.fit(),
    setAnnotating: (on) => canvas()?.setAnnotating(on),
  }));
  const html = useMemo(() => assets && page(path, source, dark, assets), [assets, path, source, dark]);
  return <iframe ref={frame} className="lf-chart" title="Mermaid diagram" srcDoc={html} />;
}
