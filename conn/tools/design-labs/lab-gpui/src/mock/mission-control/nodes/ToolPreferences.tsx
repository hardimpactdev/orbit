// The order in which Orbit asks the package managers, for one node or for every node without an order of its own.
import { useState } from "react";
import { Button, Checkbox, Dialog, Field, InlineIconButton, Select } from "../shared";
import { later } from "../firewall/fixture";
import { useActionsFail } from "../firewall/RuleDialog";
import type { NodeRecord } from "./fixture";
import { PREFERENCES, type Preferences } from "./tools";

export function ToolPreferences({ node, onSaved, onClose }: { node: NodeRecord; onSaved: (text: string) => void; onClose: () => void }) {
  const scopes = { [`This node (${node.name})`]: node.id, "Fleet default (macOS)": "macos", "Fleet default (Linux)": "linux" };
  const all = PREFERENCES.use();
  const [scope, setScope] = useState(node.id);
  const own = !!all[scope];
  const [draft, setDraft] = useState<Preferences>(all[scope] ?? all[node.platform]!);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const fails = useActionsFail();
  function move(index: number, by: number) {
    const priority = [...draft.priority];
    [priority[index], priority[index + by]] = [priority[index + by]!, priority[index]!];
    setDraft({ ...draft, priority });
  }
  function save(next: Preferences | undefined, text: string) {
    setBusy(true);
    setError("");
    later(() => {
      setBusy(false);
      if (fails) return setError("The Hub did not save the preferences (tool.preferences_conflict).");
      PREFERENCES.change((now) => ({ ...now, [scope]: next }));
      onSaved(text);
    }, 500);
  }
  return (
    <Dialog
      title="Manager preferences"
      confirm={scope === node.id ? "Save override" : "Save fleet default"}
      busy={busy}
      error={error || undefined}
      onSubmit={() => save(draft, "Saved the manager preferences.")}
      onClose={onClose}
    >
      <Field label="Apply to">
        <Select
          label="Apply to"
          value={Object.entries(scopes).find(([, id]) => id === scope)![0]}
          options={Object.keys(scopes)}
          onChange={(label) => {
            const next = scopes[label]!;
            setScope(next);
            setDraft(all[next] ?? all[node.platform]!);
            setError("");
          }}
        />
      </Field>
      <p className="mcx-nodes-lead">
        {scope !== node.id
          ? "Applies to nodes without an override."
          : own
            ? "This node has its own override."
            : "This node uses the fleet default."}{" "}
        Managers at the top take priority. Muted managers are hidden from search.
      </p>
      <ol className="mcx-nodes-managers" aria-label="Manager priority">
        {draft.priority.map((manager, index) => (
          <li key={manager} data-muted={draft.muted.includes(manager) || undefined}>
            <small>{index + 1}</small>
            <span>{manager}</span>
            <label>
              <Checkbox
                aria-label={`Mute ${manager}`}
                checked={draft.muted.includes(manager)}
                disabled={busy}
                onChange={(event) =>
                  setDraft({
                    ...draft,
                    muted: event.target.checked ? [...draft.muted, manager] : draft.muted.filter((other) => other !== manager),
                  })
                }
              />
              Mute
            </label>
            <InlineIconButton icon="arrow-up" label={`Move ${manager} up`} disabled={busy || index === 0} onClick={() => move(index, -1)} />
            <InlineIconButton
              icon="arrow-down"
              label={`Move ${manager} down`}
              disabled={busy || index === draft.priority.length - 1}
              onClick={() => move(index, 1)}
            />
          </li>
        ))}
      </ol>
      {scope === node.id && (
        <Button disabled={busy || !own} onClick={() => save(undefined, `${node.name} now uses the fleet default.`)}>
          Reset to fleet default
        </Button>
      )}
    </Dialog>
  );
}
