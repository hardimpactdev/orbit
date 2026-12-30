// The Dashboard page: the fleet in one screen, a pane for each kind of record, and what needs attention.
import { useLayoutEffect, useRef, type ReactNode } from "react";
import {
  Copy,
  Detail,
  EmptyState,
  Failed,
  Loading,
  Meter,
  Page,
  Property,
  PropertyList,
  Status,
  Table,
  useLabChoice,
  useLabRoute,
  type Column,
  type PageProps,
} from "../shared";
import { TASKS_IN_PROGRESS } from "../../MissionControlNav";
import { StatisticText } from "../../Statistic";
import { ROUTES } from "../routes/fixture";
import {
  HUB,
  startedToday,
  useFleet,
  type AttentionRow,
  type Fleet,
  type InstanceRow,
  type NodeRow,
  type ProcessRow,
  type ProjectRow,
  type ScheduleRow,
  type State,
} from "./fixture";
import "./dashboard.css";

const NONE = "—";
const percent = (ratio: number) => `${Math.round(ratio * 100)}%`;
const gigabytes = (bytes: number) => `${(bytes / 1024 ** 3).toFixed(1)}G`;
const say = ({ words, state }: State) => <Status {...(state && { state })}>{words}</Status>;

/** Where the scrollbar ends over the line under its section: inside the container's corners. */
const SCROLLBAR_END = 8;

/**
 * A section of the Dashboard: its title and count over one container with its table. Its rows scroll under their
 * headings, from under the title to the grid's line, and the container's end comes into view after the last one.
 * A native scrollbar would take width from the columns or stand beside the headings, so it draws its own.
 */
function Section({ title, count, children }: { title: string; count?: number; children: ReactNode }) {
  const area = useRef<HTMLDivElement>(null);
  const card = useRef<HTMLDivElement>(null);
  const thumb = useRef<HTMLSpanElement>(null);
  const grabbed = useRef<{ y: number; top: number; rate: number }>(null);
  /** How far the rows move for each pixel of the scrollbar. */
  const rate = useRef(1);
  // Keeps the scrollbar in step with the scroll position and the size, and the section's measures with the rows
  useLayoutEffect(() => {
    const at = area.current!;
    const sync = () => {
      const all = card.current!.getBoundingClientRect();
      const gap = parseFloat(getComputedStyle(card.current!).marginBottom);
      const rows = card.current!.querySelectorAll("tbody tr");
      // The least it may show: five whole rows and the top of a sixth
      const least = rows.length > 5 ? rows[4]!.getBoundingClientRect().bottom - all.top + 24 : all.height;
      at.style.setProperty("--least", `${least + gap}px`);
      at.style.setProperty("--all", `${all.height + gap}px`);

      const head = card.current!.querySelector("thead")?.getBoundingClientRect().height ?? 0;
      const hidden = at.scrollHeight - at.clientHeight;
      const track = at.clientHeight - head - SCROLLBAR_END;
      const size = Math.max(24, (track * (at.clientHeight - head)) / (at.scrollHeight - head));
      // Only what scrolls takes the keyboard
      if (hidden > 0) at.tabIndex = 0;
      else at.removeAttribute("tabindex");
      thumb.current!.hidden = hidden <= 0;
      thumb.current!.style.height = `${size}px`;
      thumb.current!.style.top = `${(track - size) * (at.scrollTop / (hidden || 1))}px`;
      rate.current = hidden / Math.max(1, track - size);
    };
    const observer = new ResizeObserver(sync);
    observer.observe(at);
    observer.observe(card.current!);
    at.addEventListener("scroll", sync, { passive: true });
    return () => {
      observer.disconnect();
      at.removeEventListener("scroll", sync);
    };
  }, []);
  return (
    <section className="mcx-group" aria-label={title}>
      <div className="mcx-group-head">
        <h3>{title}</h3>
        {count !== undefined && <small>{count}</small>}
      </div>
      <div className="mcx-dashboard-pane" ref={area} role="group" aria-label={title}>
        <div className="mcx-dashboard-scrollbar" aria-hidden="true">
          <span
            ref={thumb}
            onPointerDown={(event) => {
              event.preventDefault();
              event.currentTarget.setPointerCapture(event.pointerId);
              grabbed.current = { y: event.clientY, top: area.current!.scrollTop, rate: rate.current };
            }}
            onPointerMove={(event) => {
              const from = grabbed.current;
              if (from) area.current!.scrollTop = from.top + (event.clientY - from.y) * from.rate;
            }}
            onLostPointerCapture={() => (grabbed.current = null)}
          />
        </div>
        <div className="mcx-card" ref={card}>
          {children}
        </div>
      </div>
    </section>
  );
}

const measure = (key: "cpu" | "memory" | "disk", label: string, limits?: { warn: number; bad: number }, width = "15%"): Column<NodeRow> => ({
  key,
  label,
  width,
  muted: true,
  sort: (node) => node.metrics?.[key] ?? -1,
  cell: ({ metrics }) => (metrics ? <Meter ratio={metrics[key]} {...limits} /> : NONE),
});
const workerColumns: readonly Column<NodeRow>[] = [
  { key: "name", label: "Name", sort: (node) => node.name, cell: (node) => node.name },
  { key: "state", label: "Status", width: "20%", from: 480, sort: (node) => node.state.words, cell: (node) => say(node.state) },
  measure("cpu", "CPU"),
  measure("memory", "Mem"),
  measure("disk", "Disk", { warn: 0.8, bad: 0.9 }, "17%"),
  { key: "uptime", label: "Uptime", width: "16%", from: 480, muted: true, cell: (node) => node.metrics?.uptime ?? NONE },
];
/** A narrow row's second line: what its columns no longer say. */
const line = (...parts: readonly (string | false | undefined)[]) => parts.filter(Boolean).join(" · ");
const processDetail = (row: ProcessRow) => line(row.where, row.cpu !== undefined && `${percent(row.cpu)} CPU`, row.memory !== undefined && gigabytes(row.memory));
const scheduleDetail = (row: ScheduleRow) => line(row.where, row.calendar);
const attentionDetail = (row: AttentionRow) => line(row.kind, row.where !== NONE && row.where);
const issueDetail = (row: AttentionRow) => line(row.kind, row.where !== NONE && row.where, row.since);
const workerDetail = (node: NodeRow) => (
  <>
    {say(node.state)}
    {node.metrics && ` · ${node.metrics.uptime}`}
  </>
);
const clientDetail = (node: NodeRow) => node.address;
const clientColumns: readonly Column<NodeRow>[] = [
  { key: "name", label: "Name", width: "27%", sort: (node) => node.name, cell: (node) => node.name },
  { key: "state", label: "Status", width: "36%", sort: (node) => node.state.words, cell: (node) => say(node.state) },
  { key: "ip", label: "WireGuard IP", from: 320, cell: (node) => node.address, muted: true },
];
const projectColumns: readonly Column<ProjectRow>[] = [
  { key: "slug", label: "Slug", width: "40%", sort: (project) => project.slug, cell: (project) => project.slug },
  { key: "branch", label: "Branch", width: "30%", sort: (project) => project.branch, cell: (project) => project.branch, muted: true },
  { key: "instances", label: "Instances", align: "end", muted: true, sort: (project) => project.instances, cell: (project) => project.instances },
];
const instanceColumns: readonly Column<InstanceRow>[] = [
  { key: "name", label: "Name", width: "30%", sort: (row) => row.name, cell: (row) => row.name },
  { key: "project", label: "Project", width: "25%", sort: (row) => row.project, cell: (row) => row.project },
  { key: "node", label: "Node", width: "20%", sort: (row) => row.node, cell: (row) => row.node, muted: true },
  { key: "state", label: "Status", sort: (row) => row.state.words, cell: (row) => say(row.state) },
];
const processColumns: readonly Column<ProcessRow>[] = [
  { key: "name", label: "Name", sort: (row) => row.name, cell: (row) => row.name },
  { key: "where", label: "Where", width: "30%", from: 400, muted: true, sort: (row) => row.where, cell: (row) => row.where },
  // Where a state's words are cut short here, the tooltip has all of them
  { key: "state", label: "Status", width: "112px", sort: (row) => row.state.words, cell: (row) => <span data-tip={row.state.words}>{say(row.state)}</span> },
  {
    key: "cpu",
    label: "CPU",
    width: "48px",
    from: 400,
    align: "end",
    muted: true,
    sort: (row) => row.cpu ?? -1,
    cell: (row) => (row.cpu === undefined ? NONE : percent(row.cpu)),
  },
  {
    key: "memory",
    label: "Mem",
    width: "56px",
    from: 400,
    align: "end",
    muted: true,
    sort: (row) => row.memory ?? -1,
    cell: (row) => (row.memory === undefined ? NONE : gigabytes(row.memory)),
  },
];
const scheduleColumns: readonly Column<ScheduleRow>[] = [
  { key: "name", label: "Name", sort: (row) => row.name, cell: (row) => row.name },
  { key: "where", label: "Instance", width: "27%", from: 400, muted: true, sort: (row) => row.where, cell: (row) => row.where },
  { key: "calendar", label: "Calendar", width: "24%", from: 400, muted: true, sort: (row) => row.calendar, cell: (row) => row.calendar },
  { key: "last", label: "Last run", width: "104px", sort: (row) => row.lastRun.words, cell: (row) => say(row.lastRun) },
];
const attentionColumns: readonly Column<AttentionRow>[] = [
  { key: "kind", label: "Kind", width: "12%", from: 480, muted: true, sort: (row) => row.kind, cell: (row) => row.kind },
  { key: "name", label: "Name", sort: (row) => row.name, cell: (row) => row.name },
  { key: "where", label: "Where", width: "27%", from: 480, muted: true, sort: (row) => row.where, cell: (row) => row.where },
  { key: "state", label: "State", sort: (row) => row.state.words, cell: (row) => say(row.state) },
];
const issueColumns: readonly Column<AttentionRow>[] = [
  { key: "name", label: "Name", cell: (row) => row.name },
  { key: "kind", label: "Kind", width: "12%", from: 560, muted: true, cell: (row) => row.kind },
  { key: "state", label: "State", cell: (row) => say(row.state) },
  { key: "where", label: "Where", width: "24%", from: 560, muted: true, cell: (row) => row.where },
  { key: "since", label: "Since", width: "11%", from: 560, align: "end", muted: true, cell: (row) => row.since },
];

const STATES = ["ready", "all clear", "no metrics", "processes loading", "loading", "error", "empty"] as const;
const PAGES = { overview: "", critical: "critical", warnings: "warnings", hub: "hub" } as const;

export default function DashboardPage({ section, open }: PageProps) {
  const state = useLabChoice("Mission Control", "dashboardState", "Dashboard", STATES);
  useLabRoute(
    "Mission Control",
    "dashboardPage",
    "Dashboard page",
    Object.keys(PAGES),
    Object.entries(PAGES).find(([, id]) => id === section)?.[0] ?? "overview",
    (page) => open({ section: PAGES[page as keyof typeof PAGES] }),
  );
  const fleet = useFleet();
  const clear = state === "all clear";
  if (section === "critical" || section === "warnings")
    return <Issues critical={section === "critical"} rows={clear || state === "empty" ? [] : fleet.issues[section]} open={open} />;
  if (section === "hub") return <Hub open={open} />;
  return (
    <Page label="Dashboard">
      {state === "loading" ? (
        <Loading label="Connecting to the Orbit Hub…" />
      ) : state === "error" ? (
        <Failed
          title="Orbit did not answer"
          message="The Hub closed the connection before it sent the fleet (hub.unreachable)."
          retry={() => {}}
        />
      ) : (
        <Overview fleet={fleet} state={state} open={open} />
      )}
    </Page>
  );
}

const id = (row: { readonly id: string }) => row.id;

interface Statistic {
  readonly view: string;
  readonly label: string;
  readonly note?: string;
  /** What is read out before the number. */
  readonly name?: string;
  /** Absent while it is not known. */
  readonly value: number | undefined;
}

/** The page's address with a section of Mission Control open. */
function pageHref(view: string) {
  const url = new URL(location.href);
  for (const key of ["item", "section", "sub", "file"]) url.searchParams.delete(key);
  url.searchParams.set("view", view);
  return url.href;
}

/** How many there are of each kind of record, each a link to its page. */
function Statistics({ statistics, open }: { statistics: readonly Statistic[]; open: PageProps["open"] }) {
  return (
    <ul className="mcx-dashboard-statistics" aria-label="Fleet statistics">
      {statistics.map(({ view, label, note, name = label, value }) => (
        <li key={view}>
          <a
            className="statistic-cell"
            href={pageHref(view)}
            aria-label={`${name}, ${value ?? "not known"}`}
            onClick={(event) => {
              // A modified click opens the page elsewhere, as any link does.
              if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
              event.preventDefault();
              open({ view });
            }}
          >
            <StatisticText label={label} {...(note && { note })} value={value ?? "–"} />
          </a>
        </li>
      ))}
    </ul>
  );
}

function Overview({ fleet, state, open }: { fleet: Fleet; state: string; open: PageProps["open"] }) {
  const empty = state === "empty";
  const clear = state === "all clear";
  const waiting = state === "processes loading";
  const pick = <Row,>(rows: readonly Row[]): readonly Row[] => (empty ? [] : rows);
  /** The rows in the inspector's state: none, or all of them well. */
  const well = <Row extends { readonly state: State }>(rows: readonly Row[], words: string) =>
    pick(rows).map((row) => (clear && row.state.state ? { ...row, state: { words } } : row));
  const workers = well(fleet.workers, "Online").map((node) => (state === "no metrics" ? { ...node, metrics: undefined } : node));
  const clients = well(fleet.clients, "Online");
  const projects = pick(fleet.projects);
  const instances = well(fleet.instances, "Active");
  const processes = waiting ? [] : well(fleet.processes, "Active");
  const schedules = pick(fleet.schedules).map((row) => (clear && row.lastRun.state ? { ...row, lastRun: { words: "Succeeded" } } : row));
  const attention = waiting || clear ? [] : pick(fleet.attention);
  const statistics: readonly Statistic[] = [
    { view: "nodes", label: "Nodes", value: workers.length },
    { view: "projects", label: "Projects", value: projects.length },
    { view: "instances", label: "Instances", value: instances.length },
    { view: "routes", label: "Routes", value: empty ? 0 : ROUTES.length },
    { view: "processes", label: "Processes", value: waiting ? undefined : processes.length },
    { view: "schedules", label: "Schedules", value: schedules.length },
    { view: "tasks", label: "Tasks", name: "Tasks in progress", value: empty ? 0 : TASKS_IN_PROGRESS },
    { view: "operations", label: "Operations", note: "24h", name: "Operations in the past 24 hours", value: empty ? 0 : startedToday() },
  ];
  return (
    <>
      <Statistics statistics={statistics} open={open} />
      <div className="mcx-dashboard" data-quiet={!attention.length || undefined} data-empty={empty || undefined}>
        <Section title="Nodes" count={workers.length}>
          <Table roomy label="Nodes" columns={workerColumns} rows={workers} rowId={id} detail={workerDetail} onOpen={(row) => open({ view: "nodes", item: row.id })} empty="No nodes." />
        </Section>
        <Section title="Clients" count={clients.length}>
          <Table roomy label="Clients" columns={clientColumns} rows={clients} rowId={id} detail={clientDetail} onOpen={(row) => open({ view: "nodes", item: row.id })} empty="No clients." />
        </Section>
        <Section title="Projects" count={projects.length}>
          <Table roomy label="Projects" columns={projectColumns} rows={projects} rowId={id} onOpen={(row) => open({ view: "projects", item: row.id })} empty="No projects." />
        </Section>
        <Section title="Instances" count={instances.length}>
          <Table roomy label="Instances" columns={instanceColumns} rows={instances} rowId={id} onOpen={(row) => open({ view: "instances", item: row.id })} empty="No instances." />
        </Section>
        <Section title="Processes" {...(!waiting && { count: processes.length })}>
          <Table
            roomy
            label="Processes"
            columns={processColumns}
            rows={processes}
            rowId={id}
            detail={processDetail}
            onOpen={(row) => open({ view: "processes", item: row.id })}
            empty={waiting ? "Checking processes…" : "No processes."}
          />
        </Section>
        <Section title="Schedules" count={schedules.length}>
          <Table roomy label="Schedules" columns={scheduleColumns} rows={schedules} rowId={id} detail={scheduleDetail} onOpen={(row) => open({ view: "schedules", item: row.id })} empty="No schedules." />
        </Section>
        <Section title="Needs attention" {...(!waiting && { count: attention.length })}>
          <Table
            roomy
            label="Needs attention"
            columns={attentionColumns}
            rows={attention}
            rowId={id}
            detail={attentionDetail}
            onOpen={(row) => open(row.to)}
            empty={waiting ? "Checking processes…" : "Nothing needs attention."}
          />
        </Section>
      </div>
    </>
  );
}

/** Everything critical, or every warning. Nothing leads here: it opens by its link. */
function Issues({ critical, rows, open }: { critical: boolean; rows: readonly AttentionRow[]; open: PageProps["open"] }) {
  return (
    <Detail
      list="Dashboard"
      current={critical ? "Critical" : "Warnings"}
      onBack={() => open({})}
      title={critical ? "Critical issues" : "Warnings"}
    >
      {rows.length ? (
        <div className="mcx-dashboard-issues">
          <Table label={critical ? "Critical issues" : "Warnings"} columns={issueColumns} rows={rows} rowId={id} detail={issueDetail} onOpen={(row) => open(row.to)} />
        </div>
      ) : (
        <EmptyState icon="check-circle" title="All clear">
          {critical ? "Nothing critical right now." : "No warnings right now."}
        </EmptyState>
      )}
    </Detail>
  );
}

/** What the Hub says about itself. Also only behind its link. */
function Hub({ open }: { open: PageProps["open"] }) {
  return (
    <Detail
      list="Dashboard"
      current="Hub"
      onBack={() => open({})}
      title={HUB.name}
      properties={
        <PropertyList>
          <Property icon="circle-dot" label="Status">
            OK
          </Property>
          <Property icon="tag" label="Release">
            {HUB.release}
            <Copy value={HUB.commit} label="Copy release commit" />
          </Property>
          {HUB.facts.map((fact) => (
            <Property key={fact.label} icon={fact.icon} label={fact.label}>
              <span className="mc-cut" data-tip={fact.more}>
                {fact.value}
                {fact.more && <span className="mc-quiet"> · {fact.more}</span>}
              </span>
            </Property>
          ))}
        </PropertyList>
      }
    >
      {null}
    </Detail>
  );
}
