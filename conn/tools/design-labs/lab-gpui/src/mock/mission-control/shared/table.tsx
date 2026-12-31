// A list with columns: as much room over and under a row's words as beside them, and headings in capitals. A column
// drops out below its `from` width.
import { Children, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { Icon } from "../../Icon";
import "./shared.css";

export interface Column<Row> {
  readonly key: string;
  readonly label: string;
  readonly cell: (row: Row) => ReactNode;
  /** Makes the column sortable. */
  readonly sort?: (row: Row) => string | number;
  /** The table's width below which the column is left out. Leave it off for what always shows. */
  readonly from?: number;
  /** A CSS width. Without one a column is as wide as what is in it. */
  readonly width?: string;
  /** For long text: the column takes the room the others leave and ends in "…". Two or more share it. */
  readonly flex?: boolean;
  readonly align?: "end";
  readonly mono?: boolean;
  /** Quiet words. */
  readonly muted?: boolean;
}

export interface Order {
  readonly key: string;
  readonly descending?: boolean;
}

export function Table<Row>({
  label,
  columns,
  rows,
  rowId,
  onOpen,
  selected,
  detail,
  sortedBy,
  order: given,
  onOrder,
  empty = "Nothing here yet.",
  across = true,
  marked,
  onPoint,
}: {
  label: string;
  columns: readonly Column<Row>[];
  rows: readonly Row[];
  rowId: (row: Row) => string;
  /** Rows open a detail: by a click anywhere on them, or the first cell by key. */
  onOpen?: (row: Row) => void;
  /** The `rowId` of the row whose detail shows beside the table. */
  selected?: string;
  /** A second, quiet line in the first cell, shown only while a column is left out: `out` has their keys. A row for
   *  which it says nothing, `null`, an empty list or empty words, has none and is as high as any other. */
  detail?: (row: Row, out: readonly string[]) => ReactNode;
  /** The column and direction at first, for columns with `sort`. */
  sortedBy?: Order;
  /** With `onOrder`, the page holds the order: several tables then sort as one. */
  order?: Order | undefined;
  onOrder?: (order: Order) => void;
  empty?: ReactNode;
  /** The second line runs on under all columns. Not where another cell has two lines itself. */
  across?: boolean;
  /** Whether a row is pointed at elsewhere on the page. */
  marked?: (row: Row) => boolean;
  /** The row that the pointer or the focus is on. */
  onPoint?: (row: Row | undefined) => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(10_000);
  const [own, setOwn] = useState(sortedBy);
  const order = onOrder ? given : own;
  const setOrder = onOrder ?? setOwn;
  // Which columns there is room for
  useLayoutEffect(() => {
    const observer = new ResizeObserver(([entry]) => setWidth(entry!.contentRect.width));
    observer.observe(box.current!);
    return () => observer.disconnect();
  }, []);
  const shown = columns.filter((column) => !column.from || width >= column.from);
  const out = columns.filter((column) => !shown.includes(column)).map(({ key }) => key);
  const share = `${100 / shown.filter((column) => column.flex).length}%`;
  const by = columns.find((column) => column.key === order?.key)?.sort;
  const sorted = by
    ? [...rows].sort((a, b) => {
        const [x, y] = [by(a), by(b)];
        const step = typeof x === "number" && typeof y === "number" ? x - y : String(x).localeCompare(String(y), "en", { numeric: true });
        return order!.descending ? -step : step;
      })
    : rows;
  return (
    <div ref={box} className="mcx-table" data-across={across || undefined}>
      <table aria-label={label}>
        <thead>
          <tr>
            {shown.map((column) => (
              <th
                key={column.key}
                style={{ width: column.flex ? share : column.width }}
                data-align={column.align}
                aria-label={column.label}
                aria-sort={order?.key === column.key ? (order.descending ? "descending" : "ascending") : undefined}
              >
                {column.sort ? (
                  <button
                    type="button"
                    aria-label={column.label}
                    onClick={() =>
                      setOrder({ key: column.key, descending: order?.key === column.key && !order.descending })
                    }
                  >
                    {column.label}
                    {order?.key === column.key && <Icon name={order.descending ? "arrow-down" : "arrow-up"} />}
                  </button>
                ) : (
                  column.label
                )}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {sorted.map((row) => {
            const words = detail && out.length > 0 ? detail(row, out) : null;
            const more = Children.toArray(words).some((part) => part !== "") ? words : null;
            return (
              <tr
                key={rowId(row)}
                data-opens={onOpen ? true : undefined}
                aria-selected={selected === rowId(row) || undefined}
                data-marked={marked?.(row) || undefined}
                {...(onPoint && {
                  onPointerEnter: () => onPoint(row),
                  onPointerLeave: () => onPoint(undefined),
                  onFocus: () => onPoint(row),
                  onBlur: () => onPoint(undefined),
                })}
                onClick={(event) => {
                  // A row's own buttons and links do what they say
                  if (!(event.target as Element).closest("a, button, input, label, [popover]")) onOpen?.(row);
                }}
              >
                {shown.map((column, index) => (
                  <td
                    key={column.key}
                    data-align={column.align}
                    data-flex={column.flex || undefined}
                    data-mono={column.mono || undefined}
                    data-none={column.cell(row) === "—" || undefined}
                  >
                    {index === 0 && onOpen ? (
                      <button type="button" className="mcx-open" onClick={() => onOpen(row)}>
                        {column.cell(row)}
                      </button>
                    ) : (
                      column.cell(row)
                    )}
                    {index === 0 && more !== null && <small className="mcx-row-detail">{more}</small>}
                  </td>
                ))}
              </tr>
            );
          })}
        </tbody>
      </table>
      {!rows.length && <p className="mcx-nothing">{empty}</p>}
    </div>
  );
}
