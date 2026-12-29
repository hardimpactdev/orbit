// Installs a tool on a node: found by a search over the registries, or by its exact name.
import { useEffect, useState } from "react";
import {
  Button,
  Dialog,
  Field,
  Menu,
  PanelBar,
  PanelBarTabs,
  Pill,
  Select,
  Status,
  TextLine,
  useLabChoice,
} from "../shared";
import type { NodeRecord } from "./fixture";
import { MANAGERS, NO_TOOLS, PREFERENCES, searchTools, TOOL_SETS, type SearchGroup } from "./tools";

export interface ToolAction {
  readonly adopt: boolean;
  readonly manager: string;
  readonly name: string;
  readonly title: string;
  readonly version: string;
}
interface Props {
  readonly node: NodeRecord;
  readonly busy: boolean;
  readonly onAction: (action: ToolAction) => void;
}

const EXAMPLES: Readonly<Record<string, string>> = {
  brew: "owner/tap/package",
  "brew-cask": "owner/tap/package",
  mas: "123456789",
  composer: "vendor/package",
  npm: "@scope/package",
  uv: "ruff",
};

/** One tool, with the manager to install it with. */
function Result({ node, group, busy, onAction }: Props & { group: SearchGroup }) {
  const managers: readonly string[] = MANAGERS[node.platform];
  const set = TOOL_SETS.use()[node.id] ?? NO_TOOLS;
  const usable = group.options.filter((option) => managers.includes(option.manager));
  const [picked, setPicked] = useState(usable[0]?.manager ?? group.options[0]!.manager);
  const option = group.options.find(({ manager }) => manager === picked) ?? group.options[0]!;
  const same = (entry: { manager: string; package: string }) => entry.manager === option.manager && entry.package === option.package;
  const installed = set.tools.some(same);
  const adopt = !installed && set.found.some(same);
  return (
    <li>
      <div>
        <p>
          <strong>{group.name}</strong>
          {option.package.toLowerCase() !== group.name.toLowerCase() && <code>{option.package}</code>}
          <span>{option.version}</span>
          {option.warnings?.map((warning) => (
            <Pill key={warning} tone="warning">
              {warning}
            </Pill>
          ))}
        </p>
        <p>{group.description}</p>
        {!usable.length && <p>No matching manager is active on this node.</p>}
      </div>
      <div className="mcx-nodes-result-actions">
        <Menu
          label={`Manager for ${group.name}`}
          entries={group.options.map(({ manager }, index) => ({
            label: manager,
            checked: manager === option.manager,
            disabled: !managers.includes(manager),
            ...(managers.includes(manager) ? index === group.options.indexOf(usable[0]!) && { hint: "default" } : { hint: "not on this node" }),
            run: () => setPicked(manager),
          }))}
        >
          {(opener) => (
            <Button opens aria-label={`Manager for ${group.name}: ${option.manager}`} {...opener}>
              {option.manager}
            </Button>
          )}
        </Menu>
        <Button
          disabled={busy || installed || !usable.length}
          onClick={() =>
            onAction({ adopt, manager: option.manager, name: option.package, title: group.name, version: option.version ?? "latest" })
          }
        >
          {installed ? "Installed" : adopt ? "Adopt" : "Install"}
        </Button>
      </div>
    </li>
  );
}

function Search(props: Props) {
  const [query, setQuery] = useState("");
  const [asked, setAsked] = useState("");
  const state = useLabChoice("Mission Control", "toolSearch", "Tool search", ["ready", "error"]);
  const all = PREFERENCES.use();
  const words = query.trim();
  // The registries answer a moment after the last key
  useEffect(() => {
    const timer = setTimeout(() => setAsked(words), 350);
    return () => clearTimeout(timer);
  }, [words]);
  const groups = searchTools(asked, all[props.node.id] ?? all[props.node.platform]!);
  return (
    <>
      <Field label="Search packages" hint="Use public words only: the Hub asks the package registries.">
        <TextLine aria-label="Search packages" maxLength={128} placeholder="Tool name or description" value={query} onChange={(event) => setQuery(event.target.value)} />
      </Field>
      {words &&
        (words !== asked ? (
          <Status state="running">Searching…</Status>
        ) : state === "error" ? (
          <p className="mcx-dialog-error" role="alert">
            The registries did not answer (tool.search_timeout).
          </p>
        ) : (
          <>
            {props.node.platform === "macos" && <p className="mcx-nodes-lead">npm: the registry did not answer, so its packages are missing here.</p>}
            {groups.length ? (
              <ul className="mcx-nodes-results">
                {groups.map((group) => (
                  <Result key={group.name} group={group} {...props} />
                ))}
              </ul>
            ) : (
              <p className="mcx-nodes-lead">No matches. Try Exact package.</p>
            )}
          </>
        ))}
    </>
  );
}

function Exact({ node, busy, onAction }: Props) {
  const [manager, setManager] = useState<string>(MANAGERS[node.platform][0]);
  const [name, setName] = useState("");
  const words = name.trim();
  const wrong = manager === "mas" && words !== "" && !/^\d+$/.test(words);
  const label = manager === "mas" ? "Mac App Store ID" : "Package";
  const install = () => onAction({ adopt: false, manager, name: words, title: words, version: "latest" });
  return (
    <>
      <Field label="Manager">
        <Select label="Manager" value={manager} options={MANAGERS[node.platform]} onChange={setManager} />
      </Field>
      <Field label={label} {...(wrong && { error: "Enter the numeric Mac App Store ID." })}>
        <TextLine
          aria-label={label}
          placeholder={EXAMPLES[manager] ?? "ripgrep"}
          value={name}
          inputMode={manager === "mas" ? "numeric" : "text"}
          onChange={(event) => setName(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter" && words && !wrong && !busy) install();
          }}
        />
      </Field>
      <div className="mcx-nodes-exact">
        <Button variant="primary" disabled={!words || wrong || busy} onClick={install}>
          Install
        </Button>
      </div>
    </>
  );
}

export function InstallTool({ node, busy, onAction, onClose }: Props & { onClose: () => void }) {
  const [mode, setMode] = useState<"search" | "exact">("search");
  return (
    <Dialog title={`Install tool on ${node.name}`} wide actions={<Button onClick={onClose}>Cancel</Button>} onClose={onClose}>
      <div className="mcx-nodes-install">
        <PanelBar line label="Install mode">
          <PanelBarTabs
            underline
            label="Install mode"
            tabs={[
              { id: "search", name: "Search" },
              { id: "exact", name: "Exact package" },
            ]}
            active={mode}
            onPick={setMode}
          />
        </PanelBar>
        {busy && <Status state="running">Another tool operation is in progress.</Status>}
        {mode === "search" ? <Search node={node} busy={busy} onAction={onAction} /> : <Exact node={node} busy={busy} onAction={onAction} />}
      </div>
    </Dialog>
  );
}
