import { type Ref, useImperativeHandle, useLayoutEffect, useRef } from "react";

import { BarButton, BarDivider, BarGroup, Checkbox, EmptyNote } from "@/components/chrome";
import { Tooltip } from "@/components/ui/tooltip";
import { cn, newRowId } from "@/lib/utils";
import type { KeyValueRow } from "@/types";

/** Adds an empty row at the end, with the cursor in its name. */
export interface NameValueRowsHandle {
  add: () => void;
}

/** Names with values, each in a container: whether it counts, the name, the value, and a button that
 * removes it. The button that adds one stands on the bar over the list and calls `add`. */
export function NameValueRows({
  rows,
  noun,
  empty,
  onChange,
  ref,
}: {
  rows: readonly KeyValueRow[];
  /** What one row is: "header". */
  noun: string;
  /** What stands there without any row. */
  empty: string;
  onChange: (rows: readonly KeyValueRow[]) => void;
  ref?: Ref<NameValueRowsHandle>;
}) {
  const list = useRef<HTMLDivElement>(null);
  /** The row that gets the cursor once it is there. */
  const next = useRef<number | null>(null);
  useLayoutEffect(() => {
    if (next.current === null) return;
    const row = list.current?.children[Math.min(next.current, rows.length - 1)];
    next.current = null;
    row?.querySelector<HTMLInputElement>("input:not([type=checkbox])")?.focus();
    row?.scrollIntoView({ block: "nearest" });
  }, [rows]);
  useImperativeHandle(ref, () => ({
    add() {
      next.current = rows.length;
      onChange([...rows, { id: newRowId(), name: "", value: "", enabled: true }]);
    },
  }));

  const Noun = noun[0].toUpperCase() + noun.slice(1);
  const update = (id: string, patch: Partial<KeyValueRow>) =>
    onChange(rows.map((row) => (row.id === id ? { ...row, ...patch } : row)));

  if (rows.length === 0) return <EmptyNote>{empty}</EmptyNote>;
  return (
    <div ref={list} className="flex shrink-0 flex-col gap-1">
      {rows.map((row, index) => {
        const field = (key: "name" | "value") => (
          <input
            value={row[key]}
            onChange={(event) => update(row.id, { [key]: event.target.value })}
            placeholder={key === "name" ? Noun : "Value"}
            aria-label={`${Noun} ${key}`}
            spellCheck={false}
            autoComplete="off"
            className={cn(
              "h-full min-w-0 bg-transparent font-mono text-xs leading-5 text-ellipsis outline-none placeholder:text-muted-foreground/70",
              key === "name" ? "w-0 shrink-0 basis-2/5" : "w-0 flex-1",
              row.enabled ? "text-foreground" : "text-muted-foreground/75",
            )}
          />
        );
        return (
          <BarGroup
            key={row.id}
            role="group"
            aria-label={row.name || `New ${noun}`}
            className="group gap-2 ps-[9px]"
          >
            <Checkbox
              checked={row.enabled}
              onChange={(event) => update(row.id, { enabled: event.target.checked })}
              aria-label={row.enabled ? `Disable ${noun}` : `Enable ${noun}`}
            />
            <BarDivider />
            {field("name")}
            <BarDivider />
            {field("value")}
            <Tooltip
              label={`Remove ${noun}`}
              render={
                <BarButton
                  icon="close"
                  aria-label={`Remove ${noun}`}
                  className="opacity-0 group-focus-within:opacity-100 group-hover:opacity-100"
                  onClick={(event) => {
                    // From the keyboard the cursor goes on to the next row.
                    if (event.detail === 0 && rows.length > 1) next.current = index;
                    onChange(rows.filter((other) => other.id !== row.id));
                  }}
                />
              }
            />
          </BarGroup>
        );
      })}
    </div>
  );
}
