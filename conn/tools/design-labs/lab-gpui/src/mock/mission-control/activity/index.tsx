// The Activity page: what every node asked the Hub to do, the newest first.
import { useEffect, useRef, useState } from "react";
import {
  Button,
  DetailNotice,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  NODES,
  Page,
  PanelBarButton,
  PanelBarGroup,
  Status,
  Table,
  useLabChoice,
  type Column,
  type PageProps,
} from "../shared";
import { ActivityDetail } from "./ActivityDetail";
import { clock, duration, utc } from "../processes/workload";
import { ACTIVITIES, arriving, COMMANDS, NONE, type Activity, type ActivityStatus } from "./fixture";
import "./activity.css";

const STATUSES = ["running", "succeeded", "failed"] as const;
const words = (status: string) => status.charAt(0).toUpperCase() + status.slice(1);
export const ActivityState = ({ status }: { status: ActivityStatus }) => (
  <Status {...(status !== "succeeded" && { state: status })}>{words(status)}</Status>
);

const columns: readonly Column<Activity>[] = [
  { key: "time", label: "Time", from: 620, muted: true, sort: (row) => row.at, cell: (row) => <span className="mcx-activity-figures">{utc(row.at)}</span> },
  { key: "command", label: "Command", flex: true, sort: (row) => row.command, cell: (row) => row.command },
  { key: "status", label: "Status", sort: (row) => row.status, cell: (row) => <ActivityState status={row.status} /> },
  { key: "caller", label: "Caller", from: 620, muted: true, sort: (row) => row.caller ?? "", cell: (row) => row.caller ?? NONE },
  { key: "target", label: "Target", from: 620, muted: true, sort: (row) => row.target ?? "", cell: (row) => row.target ?? NONE },
  { key: "duration", label: "Duration", from: 620, align: "end", muted: true, sort: (row) => row.duration ?? -1, cell: (row) => duration(row.duration) },
  { key: "error", label: "Error", from: 760, flex: true, muted: true, sort: (row) => row.error ?? "", cell: (row) => row.error },
];
/** A narrow row's second line. What went wrong comes before what can be left out. */
const detail = (row: Activity) =>
  [
    isToday(row.at) ? clock(row.at) : `${new Date(row.at).toLocaleDateString("en-US", { month: "short", day: "numeric", timeZone: "UTC" })}, ${clock(row.at)}`,
    row.error,
    `${row.caller ?? NONE} → ${row.target ?? NONE}`,
    row.duration !== undefined && duration(row.duration),
  ]
    .filter(Boolean)
    .join(" · ");
const isToday = (time: number) => utc(time).slice(0, 10) === utc(ACTIVITIES[0]!.at).slice(0, 10);

const matches = (row: Activity, search: string) =>
  [row.id, row.command, row.status, row.request, row.address, row.error, row.message, row.operation, row.caller, row.target, row.properties.method, row.properties.path]
    .some((value) => value !== undefined && String(value).toLowerCase().includes(search));

const PAGE = 50;
const NAMES = NODES.map((node) => node.name).sort();
const STATES = ["ready", "arriving", "loading", "error", "refresh failed", "older failed", "empty"] as const;

export default function ActivityPage({ item, open }: PageProps) {
  const state = useLabChoice("Mission Control", "activityState", "Activity", STATES);
  const [search, setSearch] = useState("");
  const [status, setStatus] = useState("");
  const [command, setCommand] = useState("");
  const [caller, setCaller] = useState("");
  const [target, setTarget] = useState("");
  const [fresh, setFresh] = useState<readonly Activity[]>([]);
  const [busy, setBusy] = useState(false);
  // While it is live, a record comes in every few seconds
  useEffect(() => {
    if (state !== "arriving") return setFresh([]);
    const timer = setInterval(() => setFresh((rows) => (rows.length < 40 ? [arriving(rows.length + 1), ...rows] : rows)), 3000);
    return () => clearInterval(timer);
  }, [state]);
  // A refresh that has nothing new to tell
  useEffect(() => {
    if (!busy) return;
    const timer = setTimeout(() => setBusy(false), 700);
    return () => clearTimeout(timer);
  }, [busy]);

  const all = state === "empty" ? [] : [...fresh, ...ACTIVITIES];
  if (item) {
    const row = all.find((entry) => String(entry.id) === item);
    return row ? (
      <ActivityDetail key={item} activity={row} state={state} open={open} />
    ) : (
      <Missing list="Activity" current={item} onBack={() => open({})}>
        The Hub no longer has this activity.
      </Missing>
    );
  }

  const filters = [status, command, caller, target];
  const filtered = all.filter(
    (row) =>
      (!status || row.status === status.toLowerCase()) &&
      (!command || row.command === command) &&
      (!caller || row.caller === caller) &&
      (!target || row.target === target),
  );
  const key = [state, ...filters].join("|");
  return (
    <Page
      label="Activity"
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter label="Status" icon="circle-dot" value={status} options={STATUSES.map(words)} onChange={setStatus} />
          <Filter label="Command" icon="terminal" find="Find a command" value={command} options={COMMANDS} onChange={setCommand} />
          <Filter label="Caller" icon="server" value={caller} options={NAMES} onChange={setCaller} />
          <Filter label="Target" icon="target" value={target} options={NAMES} onChange={setTarget} />
        </>
      }
      actions={
        <>
          {filters.some(Boolean) && (
            <PanelBarButton
              icon="clear-circle"
              label="Clear filters"
              onClick={() => [setStatus, setCommand, setCaller, setTarget].forEach((set) => set(""))}
            />
          )}
          <PanelBarButton icon="refresh" label="Refresh activity" aria-busy={busy || undefined} disabled={busy} onClick={() => setBusy(true)} />
        </>
      }
    >
      {state === "loading" ? (
        <Loading label="Loading activity…" />
      ) : state === "error" ? (
        <Failed title="Activity not loaded" message="The Hub did not answer in time (hub.timeout)." retry={() => setBusy(true)} />
      ) : !all.length ? (
        <EmptyState icon="activity" title="No activity">
          What a node asks the Hub to do is listed here.
        </EmptyState>
      ) : (
        <Log key={key} rows={filtered} fresh={fresh.length} search={search.trim().toLowerCase()} state={state} open={open} />
      )}
    </Page>
  );
}

/** The records, a page at a time: the next one loads near the end. */
function Log({ rows, fresh, search, state, open }: { rows: readonly Activity[]; fresh: number; search: string; state: string; open: PageProps["open"] }) {
  const box = useRef<HTMLDivElement>(null);
  const [pages, setPages] = useState(1);
  const [older, setOlder] = useState<"idle" | "loading" | "failed">("idle");
  /** The newest record the reader has seen; what is above it is new. */
  const [seen, setSeen] = useState<number>();
  const loaded = rows.slice(0, pages * PAGE + fresh);
  const more = loaded.length < rows.length;
  const shown = search ? loaded.filter((row) => matches(row, search)) : loaded;
  const newest = shown[0]?.id;
  const waiting = seen === undefined ? 0 : shown.filter((row) => row.id > seen).length;

  useEffect(() => {
    if (older !== "loading") return;
    const timer = setTimeout(() => {
      if (state === "older failed") return setOlder("failed");
      setOlder("idle");
      setPages((count) => count + 1);
    }, 700);
    return () => clearTimeout(timer);
  }, [older, state]);

  // Follows the page's own scroller: what is new stays marked until the reader is back at the top
  useEffect(() => {
    const scroller = box.current!.closest(".mcx-body")!;
    const onScroll = () => {
      setSeen((at) => (scroller.scrollTop <= 2 ? undefined : (at ?? newest)));
      if (more && older === "idle" && scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 120) setOlder("loading");
    };
    scroller.addEventListener("scroll", onScroll, { passive: true });
    return () => scroller.removeEventListener("scroll", onScroll);
  }, [more, older, newest]);

  return (
    <>
      {waiting > 0 && (
        <div className="mcx-activity-new" role="status">
          <PanelBarGroup>
            <PanelBarButton icon="arrow-up" label={`Show ${waiting} new`} onClick={() => box.current!.closest(".mcx-body")!.scrollTo({ top: 0 })}>
              {waiting} new
            </PanelBarButton>
          </PanelBarGroup>
        </div>
      )}
      {state === "refresh failed" && (
        <div className="mcx-activity-notice" role="alert">
          <DetailNotice tone="error" lead="Not refreshed.">
            The Hub did not answer in time (hub.timeout).
          </DetailNotice>
        </div>
      )}
      <div ref={box} className="mcx-list">
        <Table
          label="Activity"
          roomy
          columns={columns}
          rows={shown}
          rowId={(row) => String(row.id)}
          onOpen={(row) => open({ item: String(row.id) })}
          detail={detail}
          empty="No activity matches."
        />
      </div>
      {shown.length > 0 && (
        <div className="mcx-activity-end">
          {older === "loading" ? (
            <Status state="running">Loading older activity…</Status>
          ) : older === "failed" ? (
            <Status state="failed">Older activity did not load.</Status>
          ) : (
            <span>
              {shown.length} shown{!more && " · End of the log."}
            </span>
          )}
          {more && older !== "loading" && (
            <Button onClick={() => setOlder("loading")}>{older === "failed" ? "Try again" : "Load older activity"}</Button>
          )}
        </div>
      )}
    </>
  );
}
