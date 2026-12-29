// The docked PHP toolbar, ported from GPUI `conn-panel-web-toolbar` (`lib.rs`, `requests.rs`,
// `panels.rs`, `orbit.rs`, `parts.rs`). Sizes and texts are the Rust source's.
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import laravelMark from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/laravel.svg?raw";
import phpMark from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/php.svg?raw";
import timerIcon from "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/timer.svg?raw";
import arrowDownIcon from "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/arrow-down.svg?raw";
import arrowRightIcon from "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/arrow-right.svg?raw";
import { Icon } from "./Icon";
import { PanelBar, PanelBarGroup } from "./PanelBar";
import {
  APP,
  APP_LOG,
  COMPOSER,
  EXTENSIONS,
  INSTANCE,
  JAVASCRIPT,
  PHP_SETTINGS,
  PROCESSES,
  REQUESTS,
  type Package,
  type Process,
  type Prop,
  type Query,
  type Request,
} from "./browserFixture";
import "./WebToolbar.css";

export const PANEL_IDS = [
  "requests",
  "request",
  "timings",
  "memory",
  "database",
  "models",
  "orbit",
  "environment",
] as const;
export type PanelId = (typeof PANEL_IDS)[number];

const DEFAULT_HEIGHT = 384;
const MIN_HEIGHT = 192;

const count = (n: number) => n.toLocaleString("en-US");
function ms(value: number) {
  const digits = value < 10 ? 2 : value < 100 ? 1 : 0;
  return value.toLocaleString("en-US", { maximumFractionDigits: digits }) + " ms";
}
function bytes(value: number) {
  const size = Math.abs(value);
  const sign = value < 0 ? "-" : "";
  if (size >= 1024 * 1024) return `${sign}${(size / 1024 / 1024).toFixed(2)} MB`;
  if (size >= 1024) return `${sign}${(size / 1024).toFixed(2)} KB`;
  return `${sign}${size} B`;
}
const shortClass = (name: string) => name.split("\\").at(-1)!;
const location = (file: string, line: number) => `${file.split("/").at(-1)}:${line}`;

const Svg = ({ source, className = "icon" }: { source: string; className?: string }) => (
  <span aria-hidden="true" className={className} dangerouslySetInnerHTML={{ __html: source }} />
);

/* ─── Parts (`parts.rs`) ───────────────────────────────────────────────── */

type Tone = "default" | "success" | "warning" | "info" | "danger";
const Badge = ({ tone, mono, children }: { tone?: Tone; mono?: boolean; children: ReactNode }) => (
  <span className="wt-badge" data-tone={tone ?? "outline"} data-mono={mono || undefined}>
    {children}
  </span>
);
const statusTone = (code: number): Tone =>
  code >= 500 ? "danger" : code >= 400 ? "warning" : code >= 300 ? "info" : "success";
const StatusBadge = ({ code }: { code: number }) => (
  <Badge tone={statusTone(code)} mono>
    {code}
  </Badge>
);
const MethodBadge = ({ method }: { method: string }) => (
  <Badge tone={method === "GET" ? "info" : method === "POST" ? "success" : method === "DELETE" ? "danger" : "warning"} mono>
    {method}
  </Badge>
);
const Empty = ({ children }: { children: ReactNode }) => <p className="wt-empty">{children}</p>;

type StatProps = { label: string; value: ReactNode; hint?: string | undefined; tone?: Tone };
const Stats = ({ stats }: { stats: StatProps[] }) => (
  <div className="wt-stats">
    {stats.map((s) => (
      <div className="wt-stat" key={s.label}>
        <small>{s.label}</small>
        <b data-tone={s.tone}>{s.value}</b>
        <span>{s.hint ?? "\u00a0"}</span>
      </div>
    ))}
  </div>
);
const Rows = ({ rows, mono }: { rows: (readonly [string, ReactNode])[]; mono?: boolean }) => (
  <dl className="wt-kv" data-mono={mono || undefined}>
    {rows.map(([key, value]) => (
      <div key={key}>
        <dt>{key}</dt>
        <dd>{value}</dd>
      </div>
    ))}
  </dl>
);
const Section = ({ title, aside, children }: { title: string; aside?: string; children: ReactNode }) => (
  <section className="wt-section">
    <h4>
      <span>{title}</span>
      {aside}
    </h4>
    {children}
  </section>
);
function Tabs<T extends string>({
  value,
  tabs,
  onPick,
}: {
  value: T;
  tabs: [T, string][];
  onPick: (id: T) => void;
}) {
  return (
    <div className="wt-tabs" role="tablist">
      {tabs.map(([id, label]) => (
        <button type="button" role="tab" aria-selected={id === value} key={id} onClick={() => onPick(id)}>
          {label}
        </button>
      ))}
    </div>
  );
}

type Sort = { column: string; down: boolean } | null;
type Column<T> = {
  id: string;
  label: string;
  width?: number;
  right?: boolean;
  value: (row: T) => string | number;
  cell: (row: T) => ReactNode;
};
/** A sortable table: ascending, descending, then the source order. */
function Table<T>({
  columns,
  rows,
  rowKey,
  selected,
  onSelect,
}: {
  columns: Column<T>[];
  rows: T[];
  rowKey: (row: T) => string;
  selected?: string;
  onSelect?: (row: T) => void;
}) {
  const [sort, setSort] = useState<Sort>(null);
  const column = columns.find((c) => c.id === sort?.column);
  const sorted = column
    ? [...rows].sort(
        (a, b) =>
          String(column.value(a)).localeCompare(String(column.value(b)), "en", { numeric: true }) *
          (sort!.down ? -1 : 1),
      )
    : rows;
  const size = (c: Column<T>) => (c.width ? { width: c.width, flex: "none" } : undefined);
  return (
    <div className="wt-table">
      <div className="wt-head">
        {columns.map((c) => (
          <button
            type="button"
            key={c.id}
            style={size(c)}
            data-right={c.right || undefined}
            onClick={() =>
              setSort(sort?.column !== c.id ? { column: c.id, down: false } : sort.down ? null : { column: c.id, down: true })
            }
          >
            <span>{c.label}</span>
            {sort?.column === c.id && (sort.down ? <Svg source={arrowDownIcon} /> : <Icon name="arrow-up" />)}
          </button>
        ))}
      </div>
      {sorted.map((row) => (
        <div
          className="wt-row"
          key={rowKey(row)}
          data-clickable={!!onSelect || undefined}
          data-selected={selected === rowKey(row) || undefined}
          onClick={() => onSelect?.(row)}
        >
          {columns.map((c) => (
            <div key={c.id} style={size(c)} data-right={c.right || undefined}>
              {c.cell(row)}
            </div>
          ))}
        </div>
      ))}
    </div>
  );
}

const SourceLink = ({ children, small }: { children: string; small?: boolean }) => (
  <button type="button" className="wt-source" data-small={small || undefined} title={"Open " + children}>
    {children}
  </button>
);

/** The panel's header, which is also the resize handle (`PanelShell`). */
function Header({
  icon,
  title,
  meta,
  actions,
  tabs,
}: {
  icon: ReactNode;
  title: string;
  meta?: ReactNode;
  actions?: ReactNode;
  tabs?: boolean;
}) {
  return (
    <header className="wt-header" data-tabs={tabs || undefined}>
      <span className="wt-title">
        {icon}
        <b>{title}</b>
      </span>
      {meta && <span className="wt-meta">{meta}</span>}
      {actions && <span className="wt-actions">{actions}</span>}
    </header>
  );
}
const TextButton = ({ icon, children, ...props }: { icon: string; children: ReactNode; disabled?: boolean; onClick: () => void }) => (
  <button type="button" className="wt-textbutton" {...props}>
    <Icon name={icon} />
    {children}
  </button>
);
const IconAction = ({ icon, label, ...props }: { icon: string; label: string; disabled?: boolean; onClick?: () => void }) => (
  <button type="button" className="wt-iconbutton" aria-label={label} data-tip={label} {...props}>
    <Icon name={icon} />
  </button>
);

/* ─── Requests and Request (`requests.rs`) ─────────────────────────────── */

function RequestsPanel({
  requests,
  width,
  shown,
  onSelect,
}: {
  requests: readonly Request[];
  width: number;
  shown: string;
  onSelect: (id: string) => void;
}) {
  const [search, setSearch] = useState<string | null>(null);
  const needle = search?.trim().toLowerCase() ?? "";
  const rows = requests.filter(
    (r) => !needle || [r.uri, r.component ?? "", r.route].some((s) => s.toLowerCase().includes(needle)),
  );
  const columns: Column<Request>[] = [
    {
      id: "status",
      label: "Status",
      width: 80,
      value: (r) => r.status,
      cell: (r) => (
        <span className="wt-status">
          {r.followUp && <Svg source={arrowRightIcon} />}
          <StatusBadge code={r.status} />
        </span>
      ),
    },
    { id: "method", label: "Method", width: 72, value: (r) => r.method, cell: (r) => <span className="wt-mono wt-muted">{r.method}</span> },
    { id: "uri", label: "URI", value: (r) => r.uri, cell: (r) => <span className="wt-mono wt-cut">{r.uri}</span> },
  ];
  if (width >= 768)
    columns.push({ id: "component", label: "Component", width: 144, value: (r) => r.component ?? "", cell: (r) => <span className="wt-mono wt-cut">{r.component ?? "–"}</span> });
  if (width >= 896)
    columns.push({ id: "route", label: "Route", width: 176, value: (r) => r.route, cell: (r) => <span className="wt-muted wt-cut">{r.route}</span> });
  if (width >= 672)
    columns.push({ id: "type", label: "Type", width: 72, value: (r) => r.kind, cell: (r) => <span className="wt-muted">{r.kind}</span> });
  columns.push(
    { id: "duration", label: "Duration", width: 96, right: true, value: (r) => r.duration, cell: (r) => ms(r.duration) },
    { id: "time", label: "Time", width: 96, right: true, value: (r) => r.time, cell: (r) => <span className="wt-muted">{r.time}</span> },
  );
  return (
    <>
      <Header
        icon={<Icon name="list" />}
        title="Requests"
        actions={
          <>
            {search !== null && (
              <input
                className="wt-search"
                autoFocus
                placeholder="Search URL or component"
                aria-label="Search requests"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                onKeyDown={(e) => e.key === "Escape" && setSearch(null)}
              />
            )}
            <span className="wt-group">
              <IconAction
                icon={search === null ? "search" : "close"}
                label={search === null ? "Search requests" : "Close search"}
                onClick={() => setSearch(search === null ? "" : null)}
              />
            </span>
          </>
        }
      />
      <div className="wt-scroll">
        {rows.length ? (
          <Table columns={columns} rows={rows} rowKey={(r) => r.id} selected={shown} onSelect={(r) => onSelect(r.id)} />
        ) : (
          <Empty>No requests match</Empty>
        )}
      </div>
    </>
  );
}

function Scalar({ value }: { value: unknown }) {
  if (typeof value === "string") return <span data-tone="success">"{value}"</span>;
  if (typeof value === "number") return <span data-tone="info">{value}</span>;
  if (typeof value === "boolean") return <span data-tone="warning">{String(value)}</span>;
  return <span className="wt-muted">{value === undefined ? "not loaded yet" : "null"}</span>;
}
function PropNode({ name, value, aside }: { name: string; value: unknown; aside?: ReactNode }) {
  const [open, setOpen] = useState(false);
  const branch = typeof value === "object" && value !== null;
  const entries = branch ? Object.entries(value) : [];
  const foldable = entries.length > 0;
  return (
    <div className="wt-prop">
      <div className="wt-prop-line">
        {foldable ? (
          <button type="button" aria-expanded={open} onClick={() => setOpen(!open)}>
            <Icon name={open ? "chevron-down" : "chevron-right"} />
            {name}
          </button>
        ) : (
          <>
            <i />
            <span>
              {name}
              {!branch && <span className="wt-muted">:</span>}
            </span>
          </>
        )}
        {branch ? (
          <span className="wt-muted">{Array.isArray(value) ? `[${entries.length}]` : `{${entries.length}}`}</span>
        ) : (
          <Scalar value={value} />
        )}
        {aside}
      </div>
      {foldable && open && (
        <div className="wt-prop-children">
          {entries.map(([key, child]) => (
            <PropNode key={key} name={key} value={child} />
          ))}
        </div>
      )}
    </div>
  );
}
const PropAside = ({ prop }: { prop: Prop }) => (
  <span className="wt-prop-aside">
    {prop.badges?.map((b) => (
      <Badge key={b} tone={b === "Shared" ? "info" : b === "Always" ? "success" : "warning"}>
        {b}
      </Badge>
    ))}
    {prop.source && <SourceLink>{prop.source}</SourceLink>}
  </span>
);

type RequestTab = "route" | "props" | "request" | "response" | "cookies";
function RequestPanel({ request, domain }: { request: Request; domain: string }) {
  const [tab, setTab] = useState<RequestTab>("route");
  const headers: [string, string][] =
    tab === "request"
      ? [
          ["accept", request.kind === "xhr" ? "application/json" : "text/html, application/xhtml+xml"],
          ["accept-language", "en"],
          ["cookie", "[redacted]"],
          ["host", domain],
          ["user-agent", "Mozilla/5.0 Chrome/142.0"],
          ...(request.kind === "inertia" ? ([["x-inertia", "true"]] as [string, string][]) : []),
        ]
      : [
          ["cache-control", "no-cache, private"],
          ["content-type", request.contentType === "HTML" ? "text/html; charset=UTF-8" : "application/json"],
          ["set-cookie", "[redacted], [redacted]"],
          ["vary", "X-Inertia"],
          ...(request.redirect ? ([["location", request.redirect]] as [string, string][]) : []),
        ];
  return (
    <>
      <Header
        tabs
        icon={<Icon name="globe" />}
        title="Request"
        meta={
          <>
            <StatusBadge code={request.status} />
            <MethodBadge method={request.method} />
            <span className="wt-mono wt-cut wt-fg">{request.uri}</span>
            {request.component && <SourceLink>{request.component}</SourceLink>}
          </>
        }
        actions={<span className="wt-muted">{request.kind}</span>}
      />
      <Tabs
        value={tab}
        onPick={setTab}
        tabs={[
          ["route", "Route"],
          ["props", "Props"],
          ["request", "Request headers"],
          ["response", "Response headers"],
          ["cookies", "Cookies"],
        ]}
      />
      <div className="wt-scroll">
        {tab === "route" && (
          <>
            <Stats
              stats={[
                {
                  label: "Status",
                  value: request.status,
                  hint: request.method + (request.redirect ? ` · Redirect to ${request.redirect}` : ""),
                  tone: request.status >= 400 ? "warning" : request.status >= 300 ? "default" : "success",
                },
                { label: "Duration", value: ms(request.duration), hint: "Wall time" },
                { label: "Memory", value: request.memory, hint: "Peak allocated" },
                { label: "Response", value: request.contentType, hint: request.size },
              ]}
            />
            <Rows
              rows={[
                ["Name", <span className="wt-mono">{request.route}</span>],
                ["URI", <span className="wt-mono">{request.routeUri}</span>],
                ["Action", <span className="wt-mono">{request.action}</span>],
                ["Client IP", <span className="wt-mono">–</span>],
                [
                  "Middleware",
                  <span className="wt-chain">
                    {(request.middleware ?? ["EncryptCookies", "StartSession", "Authenticate", "SubstituteBindings", "HandleInertiaRequests"]).map(
                      (name, i) => (
                        <span key={name}>
                          {i > 0 && <span className="wt-muted">→</span>}
                          <Badge mono>{name}</Badge>
                        </span>
                      ),
                    )}
                  </span>,
                ],
              ]}
            />
          </>
        )}
        {tab === "props" &&
          (request.props.length ? (
            <div className="wt-props">
              {request.props.map((p) => (
                <PropNode key={p.name} name={p.name} value={p.value} aside={<PropAside prop={p} />} />
              ))}
            </div>
          ) : (
            <Empty>No page props in this request</Empty>
          ))}
        {(tab === "request" || tab === "response") && <Rows mono rows={headers} />}
        {tab === "cookies" && (
          <Table
            rowKey={(c) => c[0]!}
            rows={[
              ["XSRF-TOKEN", "[redacted]", "/", "lax", "Secure"],
              ["bookshelf_session", "[redacted]", "/", "lax", "Secure HttpOnly"],
            ]}
            columns={[
              { id: "name", label: "Name", width: 150, value: (c) => c[0]!, cell: (c) => <span className="wt-mono wt-cut">{c[0]}</span> },
              { id: "value", label: "Value", value: (c) => c[1]!, cell: (c) => <span className="wt-mono wt-muted wt-cut">{c[1]}</span> },
              { id: "path", label: "Path", width: 64, value: (c) => c[2]!, cell: (c) => <span className="wt-mono wt-muted">{c[2]}</span> },
              { id: "sameSite", label: "SameSite", width: 80, value: (c) => c[3]!, cell: (c) => <span className="wt-muted">{c[3]}</span> },
              {
                id: "flags",
                label: "Flags",
                width: 150,
                value: (c) => c[4]!,
                cell: (c) => (
                  <span className="wt-flags">
                    {c[4]!.split(" ").map((f) => (
                      <Badge key={f}>{f}</Badge>
                    ))}
                  </span>
                ),
              },
            ]}
          />
        )}
      </div>
    </>
  );
}

/* ─── Timings, Memory, Database, Models, Environment (`panels.rs`) ─────── */

const StageBar = ({ segments }: { segments: { color: string; share: number }[] }) => (
  <div className="wt-stagebar">
    {segments.map((s, i) => (
      <span key={i} style={{ width: `${s.share * 100}%` }}>
        <i style={{ background: s.color }} />
      </span>
    ))}
  </div>
);
const Waterfall = ({
  label,
  color,
  left,
  width,
  value,
  tone,
  valueWidth,
  share,
}: {
  label: string;
  color: string;
  left: number;
  width: number;
  value: string;
  tone?: Tone | "muted";
  valueWidth: number;
  share: string;
}) => (
  <div className="wt-waterfall">
    <span>
      <i style={{ background: color }} />
      <b>{label}</b>
    </span>
    <span>
      <i style={{ left: `${left * 100}%`, width: `${width * 100}%`, background: color }} />
    </span>
    <span style={{ width: valueWidth }} data-tone={tone}>
      {value}
    </span>
    <span>{share}</span>
  </div>
);

function TimingsPanel({ request }: { request: Request }) {
  const total = request.duration;
  let start = 0;
  const rows = request.stages.map((s) => {
    const row = { ...s, left: start / total, share: s.ms / total };
    start += s.ms;
    return row;
  });
  return (
    <>
      <Header icon={<Svg source={timerIcon} />} title="Timings" actions={<b>{ms(total)}</b>} />
      <div className="wt-scroll">
        <StageBar segments={rows} />
        {rows.map((s) => (
          <Waterfall
            key={s.label}
            label={s.label}
            color={s.color}
            left={s.left}
            width={Math.max(s.share, 0.008)}
            value={ms(s.ms)}
            valueWidth={64}
            share={`${Math.round(s.share * 100)}%`}
          />
        ))}
      </div>
    </>
  );
}

function MemoryPanel({ request }: { request: Request }) {
  let at = 0;
  const steps = request.stages.map((s) => {
    const from = at;
    at += s.bytes;
    return { ...s, from, to: at };
  });
  const low = Math.min(0, ...steps.map((s) => s.to));
  const span = Math.max(0, ...steps.map((s) => s.to)) - low || 1;
  const growth = steps.filter((s) => s.bytes > 0);
  const total = growth.reduce((sum, s) => sum + s.bytes, 0);
  const limit = 256 * 1024 * 1024;
  return (
    <>
      <Header
        icon={<Icon name="memory" />}
        title="Memory"
        actions={
          <span className="wt-pairs">
            <span>
              <small>Allocated</small>
              <b>{request.memory}</b>
            </span>
            <span>
              <small>Real</small>
              <b>{request.real}</b>
            </span>
            <span>
              <small>Limit</small>
              <b>256M</b>
              <small>({((request.memoryBytes / limit) * 100).toFixed(1)}%)</small>
            </span>
          </span>
        }
      />
      <div className="wt-scroll">
        <StageBar segments={growth.map((s) => ({ color: s.color, share: s.bytes / total }))} />
        {steps.map((s) => (
          <Waterfall
            key={s.label}
            label={s.label}
            color={s.color}
            left={(Math.min(s.from, s.to) - low) / span}
            width={Math.max(Math.abs(s.bytes) / span, 0.006)}
            value={(s.bytes > 0 ? "+" : "") + bytes(s.bytes)}
            {...(s.bytes < 0 ? { tone: "success" as const } : s.bytes === 0 ? { tone: "muted" as const } : {})}
            valueWidth={80}
            share={s.bytes > 0 ? `${Math.round((s.bytes / total) * 100)}%` : "–"}
          />
        ))}
      </div>
    </>
  );
}

const SQL = /('(?:[^']|'')*')|("[^"]*"|`[^`]*`)|\b(\d+(?:\.\d+)?)\b|\b(select|from|where|and|or|is|null|not|limit|order|group|by|asc|desc|count|as|in|like|insert|into|values|update|set|delete|join|on)\b/gi;
function Sql({ sql }: { sql: string }) {
  const parts: ReactNode[] = [];
  let last = 0;
  for (const match of sql.matchAll(SQL)) {
    parts.push(sql.slice(last, match.index));
    const kind = match[1] ? "string" : match[2] ? "identifier" : match[3] ? "number" : "keyword";
    parts.push(
      <span key={match.index} data-sql={kind}>
        {match[0]}
      </span>,
    );
    last = match.index + match[0].length;
  }
  parts.push(sql.slice(last));
  return <code className="wt-sql">{parts}</code>;
}

type QueryFilter = "all" | "duplicates" | "slow";
function DatabasePanel({ request }: { request: Request }) {
  const [filter, setFilter] = useState<QueryFilter>("all");
  const [sort, setSort] = useState<Sort>(null);
  const recorded = request.queries.reduce((sum, q) => sum + q.duration, 0);
  let offset = 0;
  const all = request.queries.map((q) => {
    const row = { ...q, offset: offset / recorded, share: q.duration / recorded };
    offset += q.duration;
    return row;
  });
  const matches = (q: Query) => (filter === "all" ? true : filter === "duplicates" ? q.duplicate : q.slow);
  const visible = all.filter(matches);
  if (sort)
    visible.sort(
      (a, b) => (sort.column === "duration" ? a.duration - b.duration : a.sql.localeCompare(b.sql)) * (sort.down ? -1 : 1),
    );
  const duplicates = visible.filter((q) => q.duplicate).length;
  const total = visible.reduce((sum, q) => sum + q.duration, 0);
  const head = (id: string, label: string, right?: boolean) => (
    <button
      type="button"
      style={right ? { width: 112, flex: "none" } : undefined}
      data-right={right || undefined}
      onClick={() => setSort(sort?.column !== id ? { column: id, down: false } : sort.down ? null : { column: id, down: true })}
    >
      <span>{label}</span>
      {sort?.column === id && (sort.down ? <Svg source={arrowDownIcon} /> : <Icon name="arrow-up" />)}
    </button>
  );
  return (
    <>
      <Header
        tabs
        icon={<Icon name="database" />}
        title="Queries"
        meta={
          <>
            <span>pgsql</span>
            <i className="wt-dot" />
            <span className="wt-mono wt-fg">bookshelf</span>
          </>
        }
      />
      <Tabs
        value={filter}
        onPick={setFilter}
        tabs={[
          ["all", "All"],
          ["duplicates", `Duplicates ${all.filter((q) => q.duplicate).length}`],
          ["slow", `Slow ${all.filter((q) => q.slow).length}`],
        ]}
      />
      <div className="wt-scroll">
        <Stats
          stats={[
            { label: "Queries", value: count(visible.length) },
            { label: "Query time", value: ms(total), hint: `${Math.round((total / request.duration) * 100)}% of the request` },
            { label: "Duplicates", value: duplicates, hint: "Same SQL and bindings", tone: duplicates ? "warning" : "default" },
            { label: "Slow", value: visible.filter((q) => q.slow).length },
          ]}
        />
        {visible.length ? (
          <>
            <div className="wt-head">
              {head("query", "Query")}
              {head("duration", "Duration", true)}
            </div>
            {visible.map((q, i) => (
              <div className="wt-query" key={i}>
                <div>
                  <i data-mark={q.slow ? "slow" : q.duplicate ? "duplicate" : undefined} />
                  <div>
                    <Sql sql={q.sql} />
                    <div className="wt-query-meta">
                      <SourceLink small>{location(q.file, q.line)}</SourceLink>
                      <button type="button" className="wt-source" data-small>
                        Open in Database
                      </button>
                      {q.duplicate && <Badge tone="warning">Duplicate</Badge>}
                      {q.slow && <Badge tone="info">Slow</Badge>}
                    </div>
                  </div>
                </div>
                <div>
                  {ms(q.duration)}
                  <small>+{ms(q.offset * recorded)}</small>
                </div>
                <span className="wt-timeline">
                  <i style={{ left: `${q.offset * 100}%`, width: `${Math.max(q.share, 0.004) * 100}%` }} />
                </span>
              </div>
            ))}
          </>
        ) : (
          <Empty>No queries match</Empty>
        )}
      </div>
    </>
  );
}

function ModelsPanel({ request }: { request: Request }) {
  const max = Math.max(1, ...request.models.map((m) => m.retrieved));
  const total = request.models.reduce((sum, m) => sum + m.retrieved, 0);
  const counted = (id: "created" | "updated" | "deleted", label: string): Column<(typeof request.models)[number]> => ({
    id,
    label,
    width: 80,
    right: true,
    value: (m) => m[id] ?? 0,
    cell: (m) => (m[id] ? count(m[id]!) : <span className="wt-muted">–</span>),
  });
  return (
    <>
      <Header
        icon={<Icon name="package" />}
        title="Models"
        actions={
          <span className="wt-inline wt-muted">
            {total} retrieved
            <i className="wt-dot" />
            {request.models.length} models
          </span>
        }
      />
      <div className="wt-scroll">
        <Table
          rows={request.models}
          rowKey={(m) => m.model}
          columns={[
            {
              id: "model",
              label: "Model",
              value: (m) => shortClass(m.model),
              cell: (m) => (
                <span className="wt-model">
                  <b>{shortClass(m.model)}</b>
                  <small>{m.model}</small>
                </span>
              ),
            },
            {
              id: "retrieved",
              label: "Retrieved",
              width: 220,
              value: (m) => m.retrieved,
              cell: (m) => (
                <span className="wt-retrieved">
                  <span>{count(m.retrieved)}</span>
                  <span>
                    <i style={{ width: `${(m.retrieved / max) * 100}%` }} />
                  </span>
                </span>
              ),
            },
            counted("created", "Created"),
            counted("updated", "Updated"),
            counted("deleted", "Deleted"),
          ]}
        />
      </div>
    </>
  );
}

function EnvironmentPanel({ domain }: { domain: string }) {
  const [tab, setTab] = useState<"framework" | "php">("framework");
  return (
    <>
      <Header tabs icon={<Icon name="server" />} title="Laravel & PHP" actions={<span className="wt-muted">{domain}</span>} />
      <Tabs
        value={tab}
        onPick={setTab}
        tabs={[
          ["framework", "Laravel"],
          ["php", "PHP"],
        ]}
      />
      <div className="wt-scroll">
        {tab === "framework" ? (
          <>
            <Stats
              stats={[
                { label: "Laravel", value: APP.version },
                { label: "Environment", value: APP.environment, hint: "APP_ENV" },
                { label: "Debug", value: "On", hint: "APP_DEBUG", tone: "warning" },
                { label: "Inertia", value: APP.inertia, hint: "Client" },
              ]}
            />
            <Rows
              rows={[
                ["Timezone", APP.timezone],
                ["Locale", APP.locale],
                ["Host", <span className="wt-mono">{domain}</span>],
              ]}
            />
          </>
        ) : (
          <>
            <Stats
              stats={[
                { label: "PHP", value: APP.php, hint: "frankenphp" },
                { label: "Memory limit", value: "256M", hint: "Per request" },
                { label: "Max execution", value: "30s", hint: "Per request" },
                { label: "OPcache", value: "98.6%", hint: "Hit rate" },
              ]}
            />
            <div className="wt-columns">
              <Section title="Requests and uploads">
                <Rows rows={PHP_SETTINGS.requests.map((r) => [r[0], r[1]] as const)} />
              </Section>
              <Section title="Errors and OPcache">
                <Rows rows={PHP_SETTINGS.errors.map((r) => [r[0], r[1]] as const)} />
              </Section>
            </div>
            <Section title="Extensions" aside={`${EXTENSIONS.length} loaded`}>
              <div className="wt-extensions">
                {EXTENSIONS.map((e) => (
                  <Badge key={e} mono>
                    {e}
                  </Badge>
                ))}
              </div>
            </Section>
          </>
        )}
      </div>
    </>
  );
}

/* ─── Orbit (`orbit.rs`) ───────────────────────────────────────────────── */

type OrbitTab = "instance" | "processes" | "logs" | "composer" | "javascript";

const LogLines = ({ lines }: { lines: [string, string][] }) => (
  <div className="wt-log">
    {lines.map(([time, text], i) => (
      <div key={i}>
        <span className="wt-muted">{time}</span>
        <span>
          {text.split(/\b(INFO|WARNING|WARN|ERROR|DONE)\b/).map((piece, j) =>
            j % 2 ? (
              <span key={j} data-tone={piece === "INFO" ? "info" : piece === "DONE" ? "success" : piece === "ERROR" ? "danger" : "warning"}>
                {piece}
              </span>
            ) : (
              piece
            ),
          )}
        </span>
      </div>
    ))}
  </div>
);

export type OrbitState = {
  ready: boolean;
  onLoad: () => void;
  processes: Process[];
  onProcess: (ids: number[], status: Process["status"]) => void;
};

function Dependencies({ packages }: { packages: Package[] }) {
  return (
    <Table
      rows={packages}
      rowKey={(p) => p.name}
      columns={[
        { id: "name", label: "Package", value: (p) => p.name, cell: (p) => <span className="wt-mono wt-cut">{p.name}</span> },
        { id: "version", label: "Version", width: 112, value: (p) => p.version, cell: (p) => <span className="wt-mono">{p.version}</span> },
        { id: "constraint", label: "Requirement", width: 112, value: (p) => p.constraint, cell: (p) => <span className="wt-mono wt-muted">{p.constraint}</span> },
        { id: "type", label: "Type", width: 96, value: (p) => (p.dev ? "Dev" : "Production"), cell: (p) => <span className="wt-muted">{p.dev ? "Dev" : "Production"}</span> },
      ]}
    />
  );
}

const OrbitMark = () => <Icon name="orbit" />;

function OrbitPanel({ orbit, domain }: { orbit: OrbitState; domain: string }) {
  const [tab, setTab] = useState<OrbitTab>("instance");
  // Like Conn, a tab's data is read when the tab first opens.
  const [read, setRead] = useState<{ processes?: boolean; deps?: boolean }>({});
  const [selected, setSelected] = useState(1);
  const [following, setFollowing] = useState(true);
  const [appFollowing, setAppFollowing] = useState(true);
  if (!orbit.ready)
    return (
      <>
        <Header icon={<OrbitMark />} title="Orbit" />
        <div className="wt-gate">
          <span className="wt-muted">Orbit controls load only when you ask, for this thread's own Instance.</span>
          <TextButton icon="play" onClick={orbit.onLoad}>
            Load Orbit controls
          </TextButton>
        </div>
      </>
    );
  const { processes } = orbit;
  const process = processes.find((p) => p.id === selected) ?? processes[0]!;
  const down = processes.filter((p) => p.status === "stopped").map((p) => p.id);
  const up = processes.filter((p) => p.status === "running").map((p) => p.id);
  return (
    <>
      <Header
        icon={<OrbitMark />}
        title="Orbit"
        actions={
          tab === "processes" && (
            <span className="wt-group">
              <TextButton icon="play" disabled={!down.length} onClick={() => orbit.onProcess(down, "running")}>
                Start all
              </TextButton>
              <TextButton icon="retry" disabled={!up.length} onClick={() => orbit.onProcess(up, "running")}>
                Restart all
              </TextButton>
            </span>
          )
        }
      />
      <Tabs
        value={tab}
        onPick={(next) => {
          setTab(next);
          if (next === "processes") setRead((r) => ({ ...r, processes: true }));
          if (next === "composer" || next === "javascript") setRead((r) => ({ ...r, deps: true }));
        }}
        tabs={[
          ["instance", "Instance"],
          ["processes", "Processes"],
          ["logs", "Logs"],
          ["composer", "Composer"],
          ["javascript", read.deps ? "bun" : "JavaScript"],
        ]}
      />
      {tab === "instance" && (
        <div className="wt-scroll">
          {read.processes && (
            <Stats
              stats={[
                { label: "Processes", value: processes.length },
                { label: "Running", value: up.length, tone: "success" },
                { label: "Stopped", value: down.length },
                { label: "Crashed", value: 0 },
              ]}
            />
          )}
          <Rows
            rows={[
              ["Instance ID", INSTANCE.id],
              ["Domain", <span className="wt-mono">{domain}</span>],
              ["Node", INSTANCE.node],
            ]}
          />
        </div>
      )}
      {tab === "processes" && (
        <div className="wt-processes">
          <div className="wt-process-list">
            {processes.map((p) => (
              <div key={p.id} data-selected={p.id === process.id || undefined} onClick={() => setSelected(p.id)}>
                <i data-status={p.status} />
                <span>
                  <code>{p.name}</code>
                  <small>{p.status === "running" ? p.usage || "running" : p.status}</small>
                </span>
                <IconAction
                  icon={p.status === "running" ? "stop" : "play"}
                  label={(p.status === "running" ? "Stop " : "Start ") + p.name}
                  onClick={() => orbit.onProcess([p.id], p.status === "running" ? "stopped" : "running")}
                />
                <IconAction icon="retry" label={"Restart " + p.name} disabled={p.status !== "running"} />
              </div>
            ))}
          </div>
          <div className="wt-logpane">
            <div className="wt-loghead">
              <code>{process.name}</code>
              <code className="wt-muted wt-cut">{process.command}</code>
              <span className="wt-actions">
                <button
                  type="button"
                  className="wt-follow"
                  data-following={(following && process.status === "running") || undefined}
                  disabled={process.status !== "running"}
                  onClick={() => setFollowing(!following)}
                >
                  {following && process.status === "running" && <i />}
                  {following && process.status === "running" ? "Following" : "Follow"}
                </button>
                {!(following && process.status === "running") && (
                  <>
                    <small className="wt-muted">One-time tail</small>
                    <IconAction icon="retry" label="Read the log again" />
                  </>
                )}
                <IconAction icon="copy" label="Copy log" />
              </span>
            </div>
            <div className="wt-scroll">
              <LogLines lines={process.log} />
            </div>
          </div>
        </div>
      )}
      {tab === "logs" && (
        <>
          <div className="wt-loghead">
            <code className="wt-muted">storage/logs/laravel.log</code>
            <span className="wt-actions">
              <small className="wt-muted">{appFollowing ? "Refreshing" : "Paused"}</small>
              <TextButton icon={appFollowing ? "stop" : "play"} onClick={() => setAppFollowing(!appFollowing)}>
                {appFollowing ? "Pause" : "Follow"}
              </TextButton>
              <IconAction icon="copy" label="Copy application log" />
            </span>
          </div>
          <div className="wt-scroll">
            <LogLines lines={APP_LOG} />
          </div>
        </>
      )}
      {(tab === "composer" || tab === "javascript") && (
        <div className="wt-scroll">
          <Dependencies packages={tab === "composer" ? COMPOSER : JAVASCRIPT} />
        </div>
      )}
    </>
  );
}

/* ─── The bar (`lib.rs`) ───────────────────────────────────────────────── */

export function WebToolbar({
  pageRef,
  pinned,
  onPin,
  orbit,
  requests = REQUESTS,
  domain = APP.domain,
  line = false,
}: {
  /** A line over the bar, where the content above would run into it. */
  line?: boolean;
  /** The requests the bar reports, oldest first: the page's own unless a panel brings its own. */
  requests?: readonly Request[];
  domain?: string;
  pageRef: RefObject<HTMLDivElement | null>;
  pinned: PanelId | null;
  onPin: (id: PanelId | null) => void;
  orbit: OrbitState;
}) {
  const [hovered, setHovered] = useState<PanelId | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [width, setWidth] = useState(0);
  const [available, setAvailable] = useState(DEFAULT_HEIGHT);
  const [preferred, setPreferred] = useState(DEFAULT_HEIGHT);
  const bar = useRef<HTMLDivElement>(null);
  const timer = useRef<number>(undefined);
  const drag = useRef<{ y: number; height: number } | null>(null);
  const latest = requests.at(-1)!;
  const request = requests.find((r) => r.id === selected) ?? latest;
  // A new request is the one shown, as in Conn.
  const [seen, setSeen] = useState(latest.id);
  if (seen !== latest.id) {
    setSeen(latest.id);
    setSelected(null);
  }

  // How many measurements fit beside the request and Orbit: they leave whole, from the end.
  const content = `${width}|${request.id}`;
  const [fit, setFit] = useState({ content, count: 4 });
  if (fit.content !== content) setFit({ content, count: 4 });
  useLayoutEffect(() => {
    const element = bar.current?.querySelector(".panel-bar-box");
    if (element && fit.count > 0 && element.scrollWidth > element.clientWidth)
      setFit({ ...fit, count: fit.count - 1 });
  });

  // The bar's width decides the columns; the page's height limits the flyout.
  useLayoutEffect(() => {
    const observer = new ResizeObserver(() => {
      setWidth(bar.current?.offsetWidth ?? 0);
      const page = pageRef.current?.offsetHeight ?? 0;
      // As much room is left above the flyout as beside it.
      const inset = Number.parseFloat(getComputedStyle(bar.current!).paddingLeft);
      if (page > 12) setAvailable(page - inset);
    });
    observer.observe(bar.current!);
    if (pageRef.current) observer.observe(pageRef.current);
    return () => observer.disconnect();
  }, [pageRef]);
  useEffect(() => () => window.clearTimeout(timer.current), []);

  const later = (ms: number, next: PanelId | null) => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setHovered(next), ms);
  };
  const stay = () => window.clearTimeout(timer.current);
  const active = hovered ?? pinned;
  const min = Math.min(MIN_HEIGHT, available);
  const clamp = (value: number) => Math.min(Math.max(value, min), Math.max(available, min));
  const height = clamp(preferred);

  const item = (id: PanelId, label: string, children: ReactNode, className?: string) => (
    <button
      type="button"
      className={"wt-item" + (className ? " " + className : "")}
      aria-label={label}
      aria-expanded={active === id}
      onPointerEnter={() => later(75, id)}
      onPointerLeave={() => later(120, null)}
      onClick={() => {
        stay();
        setHovered(null);
        onPin(pinned === id ? null : id);
      }}
    >
      {children}
    </button>
  );
  const issues = request.queries.some((q) => q.duplicate || q.slow);
  const models = request.models.reduce((sum, m) => sum + m.retrieved, 0);
  const warned = orbit.ready && orbit.processes.some((p) => p.status === "stopped");

  return (
    <div className="wt">
      <PanelBar line={line} edge="bottom" label="Laravel toolbar" className="wt-bar" ref={bar}>
        <PanelBarGroup className="wt-left">
          {item(
            "requests",
            "Requests on this page",
            <>
              <Icon name="list" />
              <span>{count(requests.length)}</span>
            </>,
          )}
          {item(
            "request",
            "Request details",
            <>
              <StatusBadge code={request.status} />
              <MethodBadge method={request.method} />
              <span className="wt-muted wt-cut" data-short={(width > 0 && width < 400) || undefined}>
                {request.route}
              </span>
            </>,
            "wt-request",
          )}
        </PanelBarGroup>
        {fit.count > 0 && (
        <PanelBarGroup className="wt-measures">
          {[
            item(
              "timings",
              "Timings",
              <>
                <Svg source={timerIcon} />
                <span>{ms(request.duration)}</span>
              </>,),
            item(
              "memory",
              "Memory",
              <>
                <Icon name="memory" />
                <span>{request.memory}</span>
              </>,),
            item(
              "database",
              "Database queries",
              <>
                <span className="wt-marked" data-warn={issues || undefined}>
                  <Icon name="database" />
                </span>
                <span>{count(request.queries.length)}</span>
              </>,),
            item(
              "models",
              "Eloquent models",
              <>
                <Icon name="package" />
                <span>{count(models)}</span>
              </>,),
          ].slice(0, fit.count)}
        </PanelBarGroup>
        )}
        <PanelBarGroup>
            {item(
              "orbit",
              "Orbit",
              <span className="wt-marked" data-warn={warned || undefined}>
                <OrbitMark />
              </span>,
              "wt-orbit",
            )}
        </PanelBarGroup>
          {width >= 672 && (
            <PanelBarGroup>
              {item(
                "environment",
                "Laravel and PHP",
                <>
                  <Svg source={laravelMark} className="wt-brand" />
                  <span className="wt-muted">{APP.version.split(".").slice(0, 2).join(".")}</span>
                  <span className="wt-muted">·</span>
                  <Svg source={phpMark} className="wt-brand wt-php" />
                  <span className="wt-muted">{APP.php.split(".").slice(0, 2).join(".")}</span>
                </>,
              )}
            </PanelBarGroup>
          )}
      </PanelBar>
      {active && (
        <div
          className="wt-sheet"
          style={{ height }}
          role="group"
          aria-label={active + " panel"}
          onPointerEnter={stay}
          // Back to the pinned one, if there is one
          onPointerLeave={() => later(120, null)}
          onPointerDown={(event) => {
            const target = event.target as HTMLElement;
            if (!target.closest(".wt-header") || target.closest("button, input")) return;
            event.currentTarget.setPointerCapture(event.pointerId);
            drag.current = { y: event.clientY, height };
            // A resize pins the panel it starts on.
            stay();
            setHovered(null);
            onPin(active);
          }}
          onPointerMove={(event) => {
            if (drag.current) setPreferred(clamp(drag.current.height + drag.current.y - event.clientY));
          }}
          onPointerUp={() => (drag.current = null)}
        >
          {active === "requests" && (
            <RequestsPanel requests={requests} width={width} shown={request.id} onSelect={setSelected} />
          )}
          {active === "request" && <RequestPanel request={request} domain={domain} />}
          {active === "timings" && <TimingsPanel request={request} />}
          {active === "memory" && <MemoryPanel request={request} />}
          {active === "database" && <DatabasePanel request={request} />}
          {active === "models" && <ModelsPanel request={request} />}
          {active === "orbit" && <OrbitPanel orbit={orbit} domain={domain} />}
          {active === "environment" && <EnvironmentPanel domain={domain} />}
        </div>
      )}
    </div>
  );
}

export const initialProcesses = PROCESSES;
