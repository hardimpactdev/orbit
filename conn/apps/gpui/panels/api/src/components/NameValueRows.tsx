import { type Ref, useImperativeHandle, useLayoutEffect, useRef } from "react";

import { BarButton, BarDivider, BarGroup, Checkbox, EmptyNote } from "@/components/chrome";
import { Tooltip } from "@/components/ui/tooltip";
import { cn, newRowId } from "@/lib/utils";
import type { KeyValueRow } from "@/types";

/** Adds an empty row at the end, with the cursor in its name. */
export interface NameValueRowsHandle {
  add: () => void;
}

/** `text` from a textarea, which has "\n" for every line break, with those that `before` had. */
function withLineBreaks(text: string, before: string): string {
  const breaks = before.match(/\r\n?|\n/g) ?? [];
  let index = 0;
  return text.replace(/\n/g, () => breaks[index++] ?? breaks.at(-1) ?? "\n");
}

/** Names with values, each in a container: whether it counts, the name, the value, and a button that
 * removes it. The button that adds one stands on the bar over the list and calls `add`. */
export function NameValueRows({
  rows,
  noun,
  empty,
  multiline = false,
  onChange,
  ref,
}: {
  rows: readonly KeyValueRow[];
  /** What one row is: "header". */
  noun: string;
  /** What stands there without any row. */
  empty: string;
  /** A value can have more than one line. */
  multiline?: boolean;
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
        const fieldClass = cn(
          "w-0 min-w-0 bg-transparent font-mono text-xs outline-none placeholder:text-muted-foreground/70",
          row.enabled ? "text-foreground" : "text-muted-foreground/75",
        );
        const lineClass = "h-6.5 leading-5 text-ellipsis";
        return (
          <BarGroup
            key={row.id}
            role="group"
            aria-label={row.name || `New ${noun}`}
            className="group h-auto min-h-7 items-start gap-2 ps-[9px]"
          >
            <Checkbox
              className="mt-1.5"
              checked={row.enabled}
              onChange={(event) => update(row.id, { enabled: event.target.checked })}
              aria-label={row.enabled ? `Disable ${noun}` : `Enable ${noun}`}
            />
            <BarDivider className="mt-1.5" />
            <input
              value={row.name}
              onChange={(event) => update(row.id, { name: event.target.value })}
              placeholder={Noun}
              aria-label={`${Noun} name`}
              spellCheck={false}
              autoComplete="off"
              className={cn(fieldClass, lineClass, "shrink-0 basis-2/5")}
            />
            <BarDivider className="mt-1.5" />
            {multiline ? (
              // One line high, and higher with the line breaks its text has. A long line scrolls.
              <textarea
                rows={1}
                value={row.value.replace(/\r\n?/g, "\n")}
                onChange={(event) =>
                  update(row.id, { value: withLineBreaks(event.target.value, row.value) })
                }
                onKeyDown={(event) => {
                  // Enter alone does as little as in a field of one line.
                  if (
                    event.key === "Enter" &&
                    !event.shiftKey &&
                    !event.altKey &&
                    !event.nativeEvent.isComposing
                  ) {
                    event.preventDefault();
                  }
                }}
                placeholder="Value"
                aria-label={`${Noun} value`}
                spellCheck={false}
                autoComplete="off"
                className={cn(
                  fieldClass,
                  "field-sizing-content max-h-56 flex-1 resize-none overflow-x-hidden overflow-y-auto py-1 leading-[18px] whitespace-pre not-focus:text-ellipsis",
                )}
              />
            ) : (
              <input
                value={row.value}
                onChange={(event) => update(row.id, { value: event.target.value })}
                placeholder="Value"
                aria-label={`${Noun} value`}
                spellCheck={false}
                autoComplete="off"
                className={cn(fieldClass, lineClass, "flex-1")}
              />
            )}
            <Tooltip
              label={`Remove ${noun}`}
              render={
                <BarButton
                  icon="close"
                  aria-label={`Remove ${noun}`}
                  className="mt-px opacity-0 group-focus-within:opacity-100 group-hover:opacity-100"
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
