// The Dashboard: how it is going, and what is changing. A verdict in one line, then one recording of everything Orbit
// measures, on one time. It lists no records: those have pages.
import { useMemo, useState, type ReactNode } from "react";
import { useLabChoice, useLabRoute, writeChoice, type LabChoice } from "../../labState";
import {
  Button,
  Copy,
  Detail,
  EmptyState,
  Failed,
  Loading,
  Menu,
  Page,
  PanelBarFilter,
  Property,
  PropertyList,
  StateIcon,
  Status,
  Table,
  type Column,
  type PageProps,
  type Place,
} from "../shared";
import { Ahead } from "../recording/Ahead";
import { HUB, isVulnerability, urgency, useIssues, withSafety, type Issue, type Issues, type State } from "./fixture";
import { PERIODS, type Period } from "../recording/clock";
import { historyOf, type History, type Scene } from "../recording/history";
import { fillingOf, NOW, outlooks, unmeasured, worstLimit, type Outlook } from "../recording/outlook";
import { linkTo, Recording } from "../recording/Recording";
import { safetyOf, standingOf } from "../recording/safety";
import { tracksOf } from "../recording/tracks";
import { ahead, count, plural } from "../recording/words";
import "./dashboard.css";

const STATES = ["ready", "one warning", "all clear", "all safe", "gap", "new", "15 machines", "real amounts", "lookup failed", "one part failed", "loading", "error"] as const;
type LabState = (typeof STATES)[number];
const SCENES: Partial<Record<LabState, Scene>> = {
  "one warning": { calm: true },
  "all clear": { calm: true },
  "all safe": { calm: true, safe: true },
  gap: { gap: true },
  new: { fresh: true, calm: true },
  "15 machines": { large: true },
  "real amounts": { large: true, real: true },
  "lookup failed": { calm: true, stale: true },
};
const PAGES = { overview: "", critical: "critical", warnings: "warnings", hub: "hub" } as const;

const PERIOD: LabChoice = {
  kind: "choice",
  section: "Mission Control",
  key: "dashboardPeriod",
  label: "Dashboard period",
  options: Object.keys(PERIODS),
  fallback: "7d",
};

export default function DashboardPage({ section, open }: PageProps) {
  const state = useLabChoice("Mission Control", "dashboardState", "Dashboard", STATES) as LabState;
  const chosen = useLabChoice(PERIOD.section, PERIOD.key, PERIOD.label, PERIOD.options, PERIOD.fallback);
  const period = (Object.hasOwn(PERIODS, chosen) ? chosen : PERIOD.fallback) as Period;
  useLabRoute(
    "Mission Control",
    "dashboardPage",
    "Dashboard page",
    Object.keys(PAGES),
    Object.entries(PAGES).find(([, id]) => id === section)?.[0] ?? "overview",
    (page) => open({ section: PAGES[page as keyof typeof PAGES] }),
  );
  const issues = shownIn(useIssues(), state);
  if (section === "critical" || section === "warnings")
    return <IssueList critical={section === "critical"} rows={withSafety(issues, safetyOf(SCENES[state] ?? {}))[section]} open={open} />;
  if (section === "hub") return <Hub open={open} />;
  return (
    <Page
      label="Dashboard"
      title={
        <>
          <span aria-hidden="true">Dashboard</span>
          {state !== "new" && <small>Against the {PERIODS[period].span} before</small>}
        </>
      }
      filters={
        <Menu
          label="Period"
          entries={Object.entries(PERIODS).map(([key, { label }]) => ({ label, checked: key === period, run: () => writeChoice(PERIOD, key) }))}
        >
          {(opener) => (
            <PanelBarFilter icon="clock" name="Period" label={`Period, ${PERIODS[period].label}`} {...opener}>
              <span>{PERIODS[period].label}</span>
            </PanelBarFilter>
          )}
        </Menu>
      }
    >
      {state === "error" ? (
        <Failed title="Dashboard not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : (
        <Overview period={period} state={state} issues={issues} open={open} />
      )}
    </Page>
  );
}

/** The problems in the inspector's state: as they are, one of them, or none. */
function shownIn(issues: Issues, state: LabState): Issues {
  if (["all clear", "all safe", "new", "lookup failed"].includes(state)) return { critical: [], warnings: [] };
  if (state === "one warning") return { critical: [], warnings: issues.warnings.filter((issue) => issue.kind === "Node") };
  return issues;
}

function Overview({ period, state, issues, open }: { period: Period; state: LabState; issues: Issues; open: PageProps["open"] }) {
  const history = useMemo(() => historyOf(period, SCENES[state]), [period, state]);
  const calm = !!SCENES[state]?.calm;
  const tracks = useMemo(() => tracksOf(history, state === "new" ? [] : unmeasured(calm)), [history, state, calm]);
  const all = useMemo(() => withSafety(issues, history.safety), [issues, history]);
  const [retried, setRetried] = useState(false);
  const providers = useMemo(() => (state === "new" ? [] : outlooks(calm)), [state, calm]);
  const waiting = state === "loading";
  const notes: Record<string, ReactNode> = {};
  if (state === "one part failed" && !retried)
    notes.visitors = (
      <>
        <span>Visitors not loaded. The Hub did not answer in time.</span>
        <Button icon="refresh" onClick={() => setRetried(true)}>
          Try again
        </Button>
      </>
    );
  else if (!history.sites.length) notes.visitors = "No site counts its visitors yet.";
  if (state === "new") {
    notes.vulnerabilities = "Nothing is known yet. The first lookup runs tomorrow at 06:00.";
    notes.updates = "Nothing is known yet. Orbit looks for updates tonight at 03:00.";
  }
  return (
    <>
      {waiting ? (
        <div className="mcx-dashboard-verdict">
          <Loading />
        </div>
      ) : (
        <Verdict issues={all} history={history} providers={providers} fresh={state === "new"} open={open} />
      )}
      <Recording history={history} tracks={tracks} open={open} waiting={waiting} notes={notes} />
      {!waiting && providers.length > 0 && <Ahead providers={providers} open={open} />}
    </>
  );
}

/** What the verdict names, and how many of the problems that covers. */
interface Named {
  readonly to: Place;
  readonly said: string;
  readonly covers: number;
}
/** What is broken, the most urgent first. The vulnerabilities that need a person are one thing to say. */
function named(critical: readonly Issue[]): readonly Named[] {
  const sorted = [...critical].sort((a, b) => urgency(a) - urgency(b));
  const unsafe = sorted.filter(isVulnerability);
  return sorted.flatMap((issue): Named[] => {
    if (!isVulnerability(issue) || unsafe.length === 1) return [{ to: issue.to, said: issue.said, covers: 1 }];
    return issue === unsafe[0] ? [{ to: { section: "critical" }, said: `${count(unsafe.length)} vulnerabilities need you`, covers: unsafe.length }] : [];
  });
}
/** Always something about safety: what is being done, or that nothing asks for a person. */
function safetyWords(history: History) {
  const { open, urgent, safety } = history;
  if (open.total === undefined) return "Nothing is known about vulnerabilities yet";
  const fixing = safety.vulnerabilities.filter((item) => standingOf(item, safety.lookedUp) === "being fixed").length;
  if (urgent.total) return fixing ? `${plural(fixing, "other vulnerability is", "other vulnerabilities are")} being fixed` : undefined;
  if (safety.lookedUp) return "None of those known by then needs you";
  return open.total ? "No known vulnerability needs you" : "No known vulnerability";
}

/** All is well, or what needs a person, in one line. Under it whether everything is safe, and what will need one. */
function Verdict({ issues, history, providers, fresh, open }: { issues: Issues; history: History; providers: readonly Outlook[]; fresh: boolean; open: PageProps["open"] }) {
  const { critical, warnings } = issues;
  const link = (to: Place, words: string) => <a {...linkTo(to, open)}>{words}</a>;
  const [first, second] = named(critical);
  const others = critical.length - (first?.covers ?? 0) - (second?.covers ?? 0);
  const coming = [
    ...providers.flatMap((provider) => {
      const limit = worstLimit(provider);
      return limit ? [{ at: limit.out!, to: { view: "ai-router", item: provider.id }, words: `${provider.name} runs out ${ahead(limit.out!, NOW)}` }] : [];
    }),
    ...history.machines.flatMap(({ id, size, daily, disk }) => {
      const { days, words, soon } = fillingOf(disk.total ?? 0, size, daily);
      return soon ? [{ at: NOW + days * 86_400_000, to: { view: "nodes", item: id }, words: `${id}’s disk is ${words}` }] : [];
    }),
  ].sort((a, b) => a.at - b.at);
  const safe = safetyWords(history);
  const state = first ? "failed" : warnings[0] ? "attention" : undefined;
  return (
    <section className="mcx-dashboard-verdict" aria-label="Verdict" data-state={state}>
      {state && <StateIcon state={state} />}
      <h3>
        {first ? (
          <>
            {link(first.to, first.said)}
            {second && (
              <>
                {others ? ", " : " and "}
                {link(second.to, second.said)}
              </>
            )}
            {others > 0 && (
              <>
                {" and "}
                {link({ section: "critical" }, `${count(others)} more ${others === 1 ? "is" : "are"} broken`)}
              </>
            )}
            .
          </>
        ) : warnings[0] ? (
          <>
            {link(warnings[0].to, warnings[0].said)}
            {warnings.length > 1 && <> and {link({ section: "warnings" }, `${count(warnings.length - 1)} more need a look`)}</>}.
          </>
        ) : fresh ? (
          "All is well so far."
        ) : (
          "All is well."
        )}
      </h3>
      <p>
        {safe && `${safe}. `}
        {fresh ? (
          "Orbit has measured for an hour, and a trend takes a day."
        ) : (
          <>
            {first && warnings.length > 0 && <>{link({ section: "warnings" }, `${plural(warnings.length, "thing")} need${warnings.length === 1 ? "s" : ""} a look`)}. </>}
            {coming.length
              ? coming.map(({ to, words }, index) => (
                  <span key={words}>
                    {index > 0 && ", "}
                    {link(to, words)}
                  </span>
                ))
              : "No disk and no AI limit runs out in the next 30 days"}
            .
          </>
        )}
      </p>
    </section>
  );
}

const say = ({ words, state }: State) => <Status {...(state && { state })}>{words}</Status>;
const issueColumns: readonly Column<Issue>[] = [
  { key: "name", label: "Name", cell: (row) => row.name },
  { key: "kind", label: "Kind", width: "12%", from: 560, muted: true, cell: (row) => row.kind },
  { key: "state", label: "State", cell: (row) => say(row.state) },
  { key: "where", label: "Where", width: "24%", from: 560, muted: true, cell: (row) => row.where },
  { key: "since", label: "Since", width: "11%", from: 560, align: "end", muted: true, cell: (row) => row.since },
];
const issueDetail = ({ kind, where, since }: Issue) => [kind, where !== "—" && where, since].filter(Boolean).join(" · ");

/** Everything critical, or every warning: where the verdict's "10 more" leads. */
function IssueList({ critical, rows, open }: { critical: boolean; rows: readonly Issue[]; open: PageProps["open"] }) {
  return (
    <Detail list="Dashboard" current={critical ? "Critical" : "Warnings"} onBack={() => open({})} title={critical ? "Critical issues" : "Warnings"}>
      {rows.length ? (
        <div className="mcx-dashboard-issues">
          <Table label={critical ? "Critical issues" : "Warnings"} columns={issueColumns} rows={rows} rowId={(row) => row.id} detail={issueDetail} onOpen={(row) => open(row.to)} />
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
