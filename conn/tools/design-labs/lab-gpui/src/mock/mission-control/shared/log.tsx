// A log: filter, wrap and copy over lines that stay at their end while more arrive.
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarSearch } from "../../PanelBar";
import "./shared.css";

export function LogPane({
  label,
  lines,
  actions,
  empty = "No lines yet.",
  note,
  loading = false,
  error,
  fill = false,
}: {
  label: string;
  lines: readonly string[];
  /** More `PanelBarButton`s, before wrap and copy. */
  actions?: ReactNode;
  empty?: string;
  /** Quiet words under the log: "live", "42 lines". */
  note?: ReactNode;
  loading?: boolean;
  /** In place of the lines: why there are none. */
  error?: string | undefined;
  /** On an item's page it takes all that is left of it, and only its lines scroll. */
  fill?: boolean;
}) {
  const [filter, setFilter] = useState("");
  const [wrap, setWrap] = useState(false);
  const box = useRef<HTMLPreElement>(null);
  const atEnd = useRef(true);
  const shown = lines.filter((line) => line.toLowerCase().includes(filter.trim().toLowerCase()));
  const follow = () => {
    if (atEnd.current) box.current!.scrollTop = box.current!.scrollHeight;
  };
  // Follows the newest line unless the reader has scrolled up. A log that is full keeps its length while lines arrive
  useLayoutEffect(follow, [shown.length, shown.at(-1), wrap]);
  // And when the pane becomes higher or lower
  useLayoutEffect(() => {
    const observer = new ResizeObserver(follow);
    observer.observe(box.current!);
    return () => observer.disconnect();
  }, []);
  return (
    <section className="mcx-log" aria-label={label} data-fill={fill || undefined}>
      <PanelBar label={`${label} toolbar`}>
        <PanelBarSearch label={`Filter ${label.toLowerCase()}`} placeholder="Filter lines" value={filter} onChange={setFilter} clearable />
        <PanelBarGroup>
          {actions}
          <PanelBarButton icon="wrap-lines" label="Wrap lines" aria-pressed={wrap} onClick={() => setWrap(!wrap)} />
          <PanelBarButton icon="copy" label="Copy" onClick={() => void navigator.clipboard.writeText(shown.join("\n"))} />
        </PanelBarGroup>
      </PanelBar>
      <pre
        ref={box}
        className="panel-bar-scroller"
        data-wrap={wrap || undefined}
        tabIndex={0}
        onScroll={({ currentTarget: at }) => {
          atEnd.current = at.scrollHeight - at.scrollTop - at.clientHeight < 8;
        }}
      >
        {error ? (
          <div data-level="error" role="alert">{error}</div>
        ) : loading ? (
          <div data-level="empty" role="status">Loading…</div>
        ) : shown.map((line, index) => (
          <div key={index} data-level={/\berror\b|\bfailed\b/i.test(line) ? "error" : /\bwarn/i.test(line) ? "warning" : undefined}>
            {line}
          </div>
        ))}
        {!error && !loading && !shown.length && <div data-level="empty">{filter ? "No line matches." : empty}</div>}
      </pre>
      {note && <p className="mcx-log-note">{note}</p>}
    </section>
  );
}
