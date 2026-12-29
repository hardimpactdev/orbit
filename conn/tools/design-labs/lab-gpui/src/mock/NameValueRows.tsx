import { useImperativeHandle, useLayoutEffect, useRef, type Ref } from "react";
import { Checkbox } from "./Checkbox";
import { Icon } from "./Icon";
import { PanelBarDivider, PanelBarGroup } from "./PanelBar";
import "./NameValueRows.css";

export interface NameValueRow {
  id: string;
  name: string;
  value: string;
  enabled: boolean;
}
/** Adds an empty row at the end, with the cursor in its name. */
export interface NameValueRowsHandle {
  add: () => void;
}

/**
 * Names with values that can be typed in place, each in a container as in a bar: whether it counts, the name,
 * the value. The button that adds one stands outside, on the bar over the list, and calls `add` on the ref.
 */
export function NameValueRows({
  rows,
  noun,
  empty,
  onChange,
  ref,
}: {
  rows: readonly NameValueRow[];
  /** What one row is, in lower case: "header". */
  noun: string;
  /** What stands there without any row. */
  empty: string;
  onChange: (rows: NameValueRow[]) => void;
  ref?: Ref<NameValueRowsHandle>;
}) {
  const list = useRef<HTMLDivElement>(null);
  const Noun = noun[0]!.toUpperCase() + noun.slice(1);
  /** The row that gets the cursor once it is there. */
  const next = useRef<number | null>(null);
  useLayoutEffect(() => {
    if (next.current === null) return;
    const row = list.current!.children[Math.min(next.current, rows.length - 1)];
    next.current = null;
    row?.querySelector<HTMLInputElement>("input:not([type=checkbox])")?.focus();
    row?.scrollIntoView({ block: "nearest" });
  }, [rows]);
  useImperativeHandle(ref, () => ({
    add() {
      next.current = rows.length;
      onChange([...rows, { id: crypto.randomUUID(), name: "", value: "", enabled: true }]);
    },
  }));
  const update = (id: string, patch: Partial<NameValueRow>) =>
    onChange(rows.map((row) => (row.id === id ? { ...row, ...patch } : row)));
  if (!rows.length) return <p className="name-value-empty">{empty}</p>;
  return (
    <div className="name-value-rows" ref={list}>
      {rows.map((row, index) => (
        <PanelBarGroup key={row.id} className="name-value-row" role="group" aria-label={row.name || `New ${noun}`}>
          <Checkbox
            checked={row.enabled}
            onChange={(event) => update(row.id, { enabled: event.target.checked })}
            aria-label={row.enabled ? `Disable ${noun}` : `Enable ${noun}`}
          />
          {(["name", "value"] as const).map((key) => [
            <PanelBarDivider key={`${key}-divider`} />,
            <input
              key={key}
              type="text"
              value={row[key]}
              placeholder={key === "name" ? Noun : "Value"}
              aria-label={`${Noun} ${key}`}
              autoComplete="off"
              spellCheck={false}
              data-field={key}
              data-off={!row.enabled || undefined}
              onChange={(event) => update(row.id, { [key]: event.target.value })}
            />,
          ])}
          <button
            type="button"
            aria-label={`Remove ${noun}`}
            data-tip={`Remove ${noun}`}
            onClick={(event) => {
              // From the keyboard the cursor goes on to the next row
              if (event.detail === 0 && rows.length > 1) next.current = index;
              onChange(rows.filter((other) => other.id !== row.id));
            }}
          >
            <Icon name="close" />
          </button>
        </PanelBarGroup>
      ))}
    </div>
  );
}
