// The Browser panel (`?panel=browser`): Conn's address bar (GPUI `conn-panel-browser/browser.rs`)
// over an invented app, with the PHP toolbar below the page.
import { useRef, useState } from "react";
import arrowRightIcon from "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/arrow-right.svg?raw";
import { APP } from "./browserFixture";
import { PanelBar, PanelBarButton, PanelBarField, PanelBarGroup } from "./PanelBar";
import { useLabChoice, writeChoice, type LabChoice } from "./labState";
import { initialProcesses, PANEL_IDS, WebToolbar, type PanelId } from "./WebToolbar";
import "./ContentBox.css";
import "./BrowserPanel.css";

const toolbarOptions = ["closed", ...PANEL_IDS] as const;
const toolbarChoice: LabChoice = {
  kind: "choice",
  section: "Browser",
  key: "toolbar",
  label: "Toolbar panel",
  options: toolbarOptions,
  fallback: "closed",
};
const orbitOptions = ["not loaded", "loaded"] as const;
const orbitChoice: LabChoice = {
  kind: "choice",
  section: "Browser",
  key: "orbit",
  label: "Orbit controls",
  options: orbitOptions,
  fallback: "not loaded",
};

const BOOKS = [
  ["The Tide Tables", "Reference", "Available"],
  ["A Field Guide to Moss", "Nature", "Available"],
  ["Night Trains North", "Travel", "Due 11 Jan"],
  ["Bread for Beginners", "Cooking", "Due 4 Jan"],
  ["The Glass Orchard", "Fiction", "Available"],
  ["Small Boats, Quiet Water", "Travel", "Available"],
  ["How Maps Lie Flat", "Reference", "Overdue"],
  ["Winter Vegetables", "Cooking", "Available"],
];

/** The invented app's page. It has its own colours, as a real page would. */
function Page({ scheme }: { scheme: Scheme }) {
  return (
    <div className="br-site" data-scheme={scheme}>
      <nav>
        <b>Bookshelf</b>
        <span aria-current="page">Books</span>
        <span>Members</span>
        <span>Loans</span>
      </nav>
      <main>
        <header>
          <div>
            <h1>Books</h1>
            <p>248 in the catalogue</p>
          </div>
          <span className="br-site-button">Add book</span>
        </header>
        <span className="br-site-search">Search titles…</span>
        <table>
          <thead>
            <tr>
              <th>Title</th>
              <th>Shelf</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {BOOKS.map(([title, shelf, status]) => (
              <tr key={title}>
                <td>{title}</td>
                <td>{shelf}</td>
                <td>
                  <em data-status={status!.split(" ")[0]}>{status}</em>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </main>
    </div>
  );
}

const schemes = ["system", "dark", "light"] as const;
type Scheme = (typeof schemes)[number];
const appearance: Record<Scheme, { icon: string; label: string }> = {
  system: { icon: "desktop", label: "Appearance: System (click for Dark)" },
  dark: { icon: "theme-dark", label: "Appearance: Dark (click for Light)" },
  light: { icon: "theme-light", label: "Appearance: Light (click for System)" },
};

export function BrowserPanel() {
  const bridge = useLabChoice("Browser", "bridge", "PHP bridge", ["on", "off"]) === "on";
  const toolbar = useLabChoice(toolbarChoice.section, toolbarChoice.key, toolbarChoice.label, toolbarOptions, "closed", bridge);
  const orbit = useLabChoice(orbitChoice.section, orbitChoice.key, orbitChoice.label, orbitOptions, "not loaded", bridge);
  const [processes, setProcesses] = useState(initialProcesses);
  const [url, setUrl] = useState(APP.url);
  const [scheme, setScheme] = useState<Scheme>("system");
  const [loads, setLoads] = useState(0);
  const page = useRef<HTMLDivElement>(null);
  return (
    <div className="lab-br">
      <PanelBar label="Browser toolbar">
        <PanelBarGroup>
          <PanelBarButton icon="arrow-left" label="Back" />
          <PanelBarButton
            icon={<span aria-hidden="true" className="icon" dangerouslySetInnerHTML={{ __html: arrowRightIcon }} />}
            label="Forward"
            disabled
          />
          <PanelBarButton icon="refresh" label="Reload" onClick={() => setLoads(loads + 1)} />
        </PanelBarGroup>
        <PanelBarField
          icon="globe"
          aria-label="Address bar"
          placeholder="Search or enter URL"
          value={url}
          onChange={(event) => setUrl(event.target.value)}
        />
        <PanelBarGroup>
          <PanelBarButton
            icon={appearance[scheme].icon}
            label={appearance[scheme].label}
            data-on={scheme !== "system"}
            onClick={() => setScheme(schemes[(schemes.indexOf(scheme) + 1) % schemes.length]!)}
          />
          <PanelBarButton icon="code" label="Open DevTools" />
          <PanelBarButton icon="external-link" label="Open in system browser" />
        </PanelBarGroup>
      </PanelBar>
      <div className="br-page content-box" ref={page}>
        <Page key={loads} scheme={scheme} />
      </div>
      {/* Without the bridge the page reports no data, and Conn draws no bar at all. */}
      {bridge && (
        <WebToolbar
          pageRef={page}
          pinned={toolbar === "closed" ? null : (toolbar as PanelId)}
          onPin={(id) => writeChoice(toolbarChoice, id ?? "closed")}
          orbit={{
            ready: orbit === "loaded",
            onLoad: () => writeChoice(orbitChoice, "loaded"),
            processes,
            onProcess: (ids, status) =>
              setProcesses((all) => all.map((p) => (ids.includes(p.id) ? { ...p, status } : p))),
          }}
        />
      )}
    </div>
  );
}
