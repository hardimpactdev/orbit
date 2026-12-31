// The Activity page: every command that someone or something gave Orbit. On top what of it stands out, what failed, how
// much there was and how long it took; under it the commands themselves, the newest first. A press on a name, a number or
// a moment up there narrows the list to exactly those, and the list's bar says to which.
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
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
  PropertyLink,
  Status,
  Table,
  useLabChoice,
  PanelBarDivider,
  StateIcon,
  type Column,
  type Order,
  type PageProps,
} from "../shared";
import { ActivityDetail } from "./ActivityDetail";
import { Moment, orderBy, useNow } from "../processes/workload";
import { activityRows, beginOf, callerOf, errorKey, findingsOf, lasted, momentAt, ORBIT, summaryOf, type By, type Choice, type Summary } from "../recording/activity";
import { PERIODS } from "../recording/clock";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import type { History } from "../recording/history";
import { Recording } from "../recording/Recording";
import { clock, count, moment, monthDay, weekday } from "../recording/words";
import { activitiesIn, arriving, NONE, type Activity, type ActivityStatus } from "./fixture";
import "./activity.css";

const STATUSES = ["running", "succeeded", "failed"] as const;
const words = (status: string) => status.charAt(0).toUpperCase() + status.slice(1);
export const ActivityState = ({ status }: { status: ActivityStatus }) => (
  <Status {...(status !== "succeeded" && { state: status })}>{words(status)}</Status>
);

const columnsAt = (now: number, open: PageProps["open"]): readonly Column<Activity>[] => [
  { key: "time", label: "Time", width: "152px", from: 620, sort: (row) => row.at, cell: (row) => <Moment time={row.at} now={now} /> },
  { key: "command", label: "Command", flex: true, sort: (row) => row.command, cell: (row) => row.command },
  { key: "status", label: "Status", sort: (row) => row.status, cell: (row) => <ActivityState status={row.status} /> },
  { key: "caller", label: "Caller", from: 620, sort: (row) => row.caller ?? "", cell: (row) => row.caller ?? "Orbit" },
  { key: "target", label: "Target", from: 620, sort: (row) => row.target ?? "", cell: (row) => row.target ?? NONE },
  { key: "duration", label: "Duration", from: 620, align: "end", sort: (row) => row.duration ?? -1, cell: (row) => (row.duration === undefined ? NONE : lasted(row.duration)) },
  { key: "error", label: "Error / Job", from: 760, flex: true, sort: (row) => row.error ?? (row.operation ? `~${row.operation}` : ""), cell: (row) => row.error ?? (row.operation && <JobLink id={row.operation} open={open} />) },
];
/** What became of a command that started a job is not in its record, but in the job's. */
const JobLink = ({ id, open }: { id: number; open: PageProps["open"] }) => (
  <PropertyLink onClick={() => open({ view: "operations", item: String(id) })}>Operation {id}</PropertyLink>
);
/** Who asked, and where it took effect. */
const between = ({ caller = "Orbit", target }: Activity) => (target ? `${caller} → ${target}` : caller);
/** A narrow row's second line: when it was, then what went wrong before what can be left out. */
const detail = (row: Activity, out: readonly string[], now: number) =>
  [
    out.includes("time") && moment(row.at, now),
    out.includes("error") && row.error,
    out.includes("caller") && between(row),
    out.includes("duration") && row.duration !== undefined && lasted(row.duration),
  ]
    .filter(Boolean)
    .join(" · ") || null;

const matches = (row: Activity, search: string) =>
  [row.id, row.command, row.status, row.request, row.address, row.error, row.message, row.operation, row.caller, row.target, row.properties.method, row.properties.path]
    .some((value) => value !== undefined && String(value).toLowerCase().includes(search));

const PAGE = 50;
const NAMES = [ORBIT, ...NODES.map((node) => node.name).sort()];
const STATES = ["ready", "many errors", "arriving", "loading", "error", "refresh failed", "older failed", "empty"] as const;
const NEWEST: Order = { key: "time", descending: true };
/** What this page is of, and what the page beside it is of. */
const MEANING = "Every command that someone or something gives Orbit. The long jobs that it carries out are in Operations.";

/** What the list is narrowed to. */
interface Narrowed {
  readonly status: string;
  readonly command: string;
  readonly caller: string;
  readonly target: string;
  readonly error: string;
  /** Took at least so many milliseconds. */
  readonly slow?: number | undefined;
  /** A moment of the rows, by its place in the period. */
  readonly moment?: number | undefined;
}
const ALL: Narrowed = { status: "", command: "", caller: "", target: "", error: "" };

/** A moment as short as it can be said beside other filters: "Sat 09:00–12:00", "Today 14:00–now", "26 Dec". */
function shortMoment(history: History, at: number) {
  const { from, to } = momentAt(history, at);
  const today = at === history.starts.length - 1;
  if (history.period === "30d") return today ? "Today" : monthDay(from);
  return `${today || from >= Math.floor(history.starts.at(-1)! / 86_400_000) * 86_400_000 ? "Today" : weekday(from)} ${clock(from)}–${today ? "now" : clock(to)}`;
}

export default function ActivityPage({ item, open }: PageProps) {
  const state = useLabChoice("Mission Control", "activityState", "Activity", STATES);
  const [search, setSearch] = useState("");
  const [narrowed, setNarrowed] = useState(ALL);
  const [by, setBy] = useState<By>("command");
  const [order, setOrder] = useState(NEWEST);
  /** The list goes on into what was before the period. */
  const [beyond, setBeyond] = useState(false);
  const [fresh, setFresh] = useState<readonly Activity[]>([]);
  const [busy, setBusy] = useState(false);
  const fleet = useFleet();
  const { history } = fleet;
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
  // Another period has other moments
  useEffect(() => {
    setNarrowed((now) => ({ ...now, moment: undefined, slow: undefined }));
    setBeyond(false);
  }, [history.period]);

  const kept = activitiesIn(fleet.scene, state === "many errors");
  const all = useMemo(() => [...fresh, ...kept], [fresh, kept]);
  const summary = useMemo(() => summaryOf(all, history), [all, history]);
  const opening = useRowState(fleet, "failed", "Failed commands");
  const links = useLinks((row: Activity) => [
    ...(row.status === "failed" ? [`error:${errorKey(row.command, row.error ?? "")}`] : []),
    by === "command" ? `command:${row.command}` : `caller:${callerOf(row)}`,
  ]);
  const within = useMemo(() => (beyond ? all : all.filter((row) => row.at >= beginOf(history))), [all, history, beyond]);
  const commands = useMemo(() => [...new Set(within.map((row) => row.command))].sort(), [within]);
  const filtered = useMemo(() => {
    const { status, command, caller, target, error, slow, moment } = narrowed;
    const time = moment === undefined ? undefined : momentAt(history, moment);
    const rows = within.filter(
      (row) =>
        (!status || row.status === status.toLowerCase()) &&
        (!command || row.command === command) &&
        (!caller || callerOf(row) === caller) &&
        (!target || row.target === target) &&
        (!error || row.error === error) &&
        (slow === undefined || (row.duration ?? -1) >= slow) &&
        (!time || (row.at >= time.from && row.at < time.to)),
    );
    // The list loads a page at a time, so the slowest have to be found among all
    return order.key === "duration" ? rows.sort((a, b) => ((a.duration ?? -1) - (b.duration ?? -1)) * (order.descending ? -1 : 1)) : rows;
  }, [within, narrowed, history, order]);

  const narrow = (part: Partial<Narrowed>) => setNarrowed((now) => ({ ...now, ...part }));
  const is = ({ command = "", caller = "", error = "", failed, slow, slowest }: Choice) =>
    narrowed.command === command &&
    narrowed.caller === caller &&
    narrowed.error === error &&
    narrowed.status === (failed ? "Failed" : "") &&
    narrowed.slow === slow &&
    (order.key === "duration") === !!slowest;
  /** What a name or a number up there stands for, and nothing else but the moment that was chosen. A second press lets go. */
  const choose = (choice: Choice) => {
    const off = is(choice);
    const { command = "", caller = "", error = "", failed, slow, slowest } = off ? {} : choice;
    setNarrowed(({ moment }) => ({ ...ALL, command, caller, error, status: failed ? "Failed" : "", slow, moment }));
    setOrder(slowest ? { key: "duration", descending: true } : NEWEST);
  };
  const tracks = useMemo(() => activityRows(summary, by, is, choose, narrowed.moment), [summary, by, narrowed, order]);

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

  const reset = () => {
    setNarrowed(ALL);
    setOrder(NEWEST);
  };
  const { status, command, caller, target, error, slow, moment: at } = narrowed;
  const used = !!(status || command || caller || target || error || slow !== undefined || at !== undefined);
  const refresh = <PanelBarButton icon="refresh" label="Refresh activity" aria-busy={busy || undefined} disabled={busy} onClick={() => setBusy(true)} />;
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Activity" title={<span aria-hidden="true">Activity</span>} actions={refresh}>
        {state === "empty" ? (
          <EmptyState icon="activity" title="No activity">
            {MEANING}
          </EmptyState>
        ) : (
          <Failed title="Activity not loaded" message="The Hub did not answer in time." retry={() => setBusy(true)} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  /** What the list is narrowed to, in words. */
  const said = [status, command, error, caller, target, slow !== undefined && `over ${lasted(slow)}`, at !== undefined && shortMoment(history, at)].filter(Boolean).join(" · ");
  const key = [state, history.period, order.key, ...Object.values(narrowed)].join("|");
  // Those that are chosen stay drawn in every row
  const chosen = [error && `error:${errorKey(command, error)}`, by === "command" ? command && `command:${command}` : caller && `caller:${caller}`].filter((part) => !!part) as string[];
  /** A filter that is only there while it is used: it is set up in the rows. */
  const only = (label: string, icon: string, value: string, clear: () => void) => <Filter label={label} icon={icon} value={value} options={[value]} all="Any" onChange={clear} />;
  return (
    <Page
      label="Activity"
      period={
        <>
          {(["command", "caller"] as const).map((part) => (
            <PanelBarButton key={part} label={`By ${part}`} aria-pressed={by === part} onClick={() => setBy(part)}>
              By {part}
            </PanelBarButton>
          ))}
          <PanelBarDivider />
          <PeriodFilter />
        </>
      }
      rows={
        <>
          <Findings summary={summary} loading={loading} is={is} choose={choose} />
          <Recording
            history={history}
            tracks={tracks}
            open={open}
            waiting={loading}
            notes={opening.notes}
            {...links.rows}
            {...(!links.rows.marked && chosen.length > 0 && { marked: chosen })}
            chosen={at}
            onChoose={(next) => narrow({ moment: next })}
            long
          />
        </>
      }
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter label="Status" icon="circle-dot" value={status} options={STATUSES.map(words)} onChange={(next) => narrow({ status: next, ...(next !== "Failed" && { error: "" }) })} />
          <Filter label="Command" icon="terminal" find="Find a command" value={command} options={commands} onChange={(next) => narrow({ command: next, error: "" })} />
          {!!error && only("Error", "error-circle", error, () => narrow({ error: "" }))}
          <Filter label="Caller" icon="server" value={caller} options={NAMES} onChange={(next) => narrow({ caller: next })} />
          <Filter label="Target" icon="target" value={target} options={NODES.map((node) => node.name)} onChange={(next) => narrow({ target: next })} />
          {slow !== undefined && only("Duration", "clock", `Over ${lasted(slow)}`, () => (setOrder(NEWEST), narrow({ slow: undefined })))}
          {at !== undefined && only("Time", "scheduled", shortMoment(history, at), () => narrow({ moment: undefined }))}
        </>
      }
      actions={
        <>
          {used && (
            <PanelBarButton icon="close" className="mcx-activity-reset" label={`${count(filtered.length)} of ${count(within.length)} shown. Show all`} data-tip="Show all" onClick={reset}>
              <span className="mcx-activity-count">
                {count(filtered.length)} of {count(within.length)}
              </span>
            </PanelBarButton>
          )}
          {refresh}
        </>
      }
    >
      {loading ? (
        <Loading label="Loading activity…" />
      ) : state === "error" ? (
        <Failed title="Activity not loaded" message="The Hub did not answer in time (hub.timeout)." retry={() => setBusy(true)} />
      ) : (
        <Log
          key={key}
          rows={filtered}
          fresh={fresh.length}
          search={search.trim().toLowerCase()}
          state={state}
          open={open}
          links={links.list}
          order={order}
          onOrder={(next) => setOrder(orderBy(next, order, ["time", "duration"]))}
          said={
            used && (
              // Without the room for what each filter says, one line says it all
              <p className="mcx-activity-said">
                <span>
                  {count(filtered.length)} of {count(within.length)}: {said}
                </span>
                <PropertyLink action onClick={reset}>
                  Show all
                </PropertyLink>
              </p>
            )
          }
          end={beyond ? "End of the log." : `End of the last ${PERIODS[history.period].span}.`}
          {...(!beyond && within.length < all.length && at === undefined && { onBeyond: () => setBeyond(true) })}
        />
      )}
    </Page>
  );
}

/** In a sentence each what is not as it was in the period before. A press shows it in the list. */
function Findings({ summary, loading, is, choose }: { summary: Summary; loading: boolean; is: (choice: Choice) => boolean; choose: (choice: Choice) => void }) {
  const found = useMemo(() => findingsOf(summary), [summary]);
  const { history, every } = summary;
  const [first] = found;
  return (
    <div className="mcx-activity-findings" role="status" aria-label="What stands out">
      {loading ? null : first ? (
        <>
          <StateIcon state={first.bad ? "failed" : "attention"} />
          <p>
            {found.map((finding) => (
              <span key={finding.name + finding.said}>
                <button type="button" aria-pressed={is(finding.choice)} data-tip={is(finding.choice) ? "Shows all again" : "Shows them in the list"} onClick={() => choose(finding.choice)}>
                  {finding.name}
                </button>{" "}
                {finding.said}.{" "}
              </span>
            ))}
          </p>
        </>
      ) : (
        <p>{every.all.before === undefined ? "There is nothing to compare with yet." : `Nothing stands out against the ${PERIODS[history.period].span} before.`}</p>
      )}
    </div>
  );
}

/** How far its page is scrolled when the list begins right under its bar. */
const startOf = (list: HTMLElement) => list.offsetTop - (list.closest(".mcx-body")!.querySelector<HTMLElement>(".mcx-list-bar")?.offsetHeight ?? 0);
/** The records, a page at a time: the next one loads near the end. */
function Log({
  rows,
  fresh,
  search,
  state,
  open,
  links,
  order,
  onOrder,
  said,
  end,
  onBeyond,
}: {
  rows: readonly Activity[];
  fresh: number;
  search: string;
  state: string;
  open: PageProps["open"];
  links: ReturnType<typeof useLinks<Activity>>["list"];
  order: Order;
  onOrder: (order: Order) => void;
  /** What it is narrowed to. */
  said: ReactNode;
  /** What it says when there is nothing more, and what shows still older ones. */
  end: ReactNode;
  onBeyond?: () => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [pages, setPages] = useState(1);
  const [older, setOlder] = useState<"idle" | "loading" | "failed">("idle");
  /** The newest record the reader has seen; what is above it is new. */
  const [seen, setSeen] = useState<number>();
  const loaded = rows.slice(0, pages * PAGE + fresh);
  const more = loaded.length < rows.length;
  const shown = search ? loaded.filter((row) => matches(row, search)) : loaded;
  const newest = shown.reduce((most, row) => Math.max(most, row.id), 0);
  const now = useNow(true);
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
      setSeen((at) => (scroller.scrollTop <= startOf(box.current!) + 2 ? undefined : (at ?? newest)));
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
            <PanelBarButton icon="arrow-up" label={`Show ${waiting} new`} onClick={() => box.current!.closest(".mcx-body")!.scrollTo({ top: startOf(box.current!) })}>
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
      {said}
      <div ref={box} className="mcx-list">
        <Table
          label="Activity"
          {...links}
          order={order}
          onOrder={onOrder}
          columns={columnsAt(now, open)}
          rows={shown}
          rowId={(row) => String(row.id)}
          onOpen={(row) => open({ item: String(row.id) })}
          detail={(row, out) => detail(row, out, now)}
          empty="No activity matches."
        />
      </div>
      {(shown.length > 0 || onBeyond) && (
        <div className="mcx-activity-end">
          {older === "loading" ? (
            <Status state="running">Loading older activity…</Status>
          ) : older === "failed" ? (
            <Status state="failed">Older activity did not load.</Status>
          ) : (
            <span>
              {count(shown.length)} shown{!more && ` · ${String(end)}`} {MEANING}
            </span>
          )}
          {older !== "loading" && (more || onBeyond) && (
            <Button onClick={() => (more ? setOlder("loading") : onBeyond!())}>{older === "failed" ? "Try again" : order.key === "duration" && more ? "Load more" : "Load older activity"}</Button>
          )}
        </div>
      )}
    </>
  );
}
