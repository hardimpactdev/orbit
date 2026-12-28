// Lab-only State inspector: a Figma-style column beside the window that switches fixture states.
import { useState, useSyncExternalStore } from "react";
import {
  readChoice,
  resetChoices,
  subscribe,
  useLabControls,
  writeChoice,
  type LabControl,
} from "./labState";
import "./LabInspector.css";

const openKey = "conn.gpui-lab.inspector";
function readOpen() {
  try {
    return localStorage.getItem(openKey) !== "closed";
  } catch {
    return true;
  }
}
export function LabInspector({ appearance, panel }: { appearance: string; panel: string | null }) {
  const [open, setOpen] = useState(readOpen);
  const controls = useLabControls();
  // Choices write the URL; re-read it so the segments follow other writers too.
  const search = useSyncExternalStore(subscribe, () => location.search);
  function toggle(next: boolean) {
    setOpen(next);
    try {
      localStorage.setItem(openKey, next ? "open" : "closed");
    } catch {
      /* The column still toggles for this page. */
    }
  }
  if (!open)
    return (
      <button
        type="button"
        className="lab-inspector-tab"
        data-theme={appearance}
        onClick={() => toggle(true)}
        aria-label="Show State inspector"
      >
        State
      </button>
    );
  const sections = new Map<string, LabControl[]>();
  for (const control of controls) sections.set(control.section, [...(sections.get(control.section) ?? []), control]);
  const changed = [...new URLSearchParams(search).keys()].some((k) => k.startsWith("state."));
  return (
    <aside className="lab-inspector" data-theme={appearance} aria-label="State inspector">
      <header>
        <strong>State</strong>
        <button type="button" disabled={!changed} onClick={resetChoices} title="Back to every default">
          Reset all
        </button>
        <button type="button" aria-label="Hide State inspector" onClick={() => toggle(false)}>
          ×
        </button>
      </header>
      {sections.size === 0 && (
        <p className="lab-inspector-empty">
          {panel ? "This panel has no states to switch yet." : "Open a panel to switch its states."}
        </p>
      )}
      {[...sections].map(([section, items]) => {
        const groups: (
          | Exclude<LabControl, { kind: "action" }>
          | { kind: "actions"; items: Extract<LabControl, { kind: "action" }>[] }
        )[] = [];
        for (const control of items) {
          const prev = groups.at(-1);
          if (control.kind === "action") {
            if (prev?.kind === "actions") prev.items.push(control);
            else groups.push({ kind: "actions", items: [control] });
          } else {
            groups.push(control);
          }
        }
        return (
          <section key={section}>
            <h3>{section}</h3>
            {groups.map((control) =>
              control.kind === "actions" ? (
                <div
                  key={control.items.map((a) => a.key).join("+")}
                  className={control.items.length > 1 ? "lab-inspector-actions" : undefined}
                >
                  {control.items.map((action) => (
                    <button
                      type="button"
                      key={action.key}
                      className="lab-inspector-action"
                      title={action.title}
                      onClick={action.run}
                    >
                      {action.label}
                    </button>
                  ))}
                </div>
              ) : control.kind === "readout" ? (
                <div key={control.key} className="lab-inspector-readout" aria-label={control.label}>
                  <span className="lab-inspector-readout-label">{control.label}</span>
                  <dl>
                    {control.rows.map((row) => (
                      <div key={row.label}>
                        <dt>{row.label}</dt>
                        <dd data-tone={row.tone ?? "neutral"}>{row.value}</dd>
                      </div>
                    ))}
                  </dl>
                  {control.note && <p className="lab-inspector-readout-note">{control.note}</p>}
                </div>
              ) : (
                <div key={control.key} className="lab-inspector-row" role="radiogroup" aria-label={control.label}>
                  <span>{control.label}</span>
                  <div>
                    {control.options.map((option) => {
                      const value =
                        control.route?.value ?? readChoice(control.section, control.key, control.fallback);
                      return (
                        <button
                          type="button"
                          key={option}
                          role="radio"
                          aria-checked={value === option}
                          onClick={() =>
                            control.route ? control.route.select(option) : writeChoice(control, option)
                          }
                        >
                          {option}
                        </button>
                      );
                    })}
                  </div>
                </div>
              ),
            )}
          </section>
        );
      })}
      <footer>States live in the URL, so a copied link opens the same state.</footer>
    </aside>
  );
}
