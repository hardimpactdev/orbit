// The Dashboard: how it is going, and what is changing. A verdict in one line, then one recording of everything Orbit
// measures, on one time. It lists no records: those have pages.
import { useMemo, useState, type ReactNode } from "react";
import { useLabRoute } from "../../labState";
import {
  Copy,
  Detail,
  EmptyState,
  Failed,
  Loading,
  Page,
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
import { PERIODS } from "../recording/clock";
import { PeriodFilter, useFleet, type Fleet, type FleetState } from "../recording/fleet";
import type { History } from "../recording/history";
import { fillingOf, NOW, outlooks, worstLimit, type Outlook } from "../recording/outlook";
import { linkTo, Recording } from "../recording/Recording";
import { NotLoaded } from "../recording/Rows";
import { safetyOf, standingOf } from "../recording/safety";
import { ahead, count, plural } from "../recording/words";
import "./dashboard.css";

const PAGES = { overview: "", critical: "critical", warnings: "warnings", hub: "hub" } as const;

export default function DashboardPage({ section, open }: PageProps) {
  const fleet = useFleet();
  const { state, scene, period } = fleet;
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
    return <IssueList critical={section === "critical"} rows={withSafety(issues, safetyOf(scene))[section]} open={open} />;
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
      filters={<PeriodFilter />}
    >
      {state === "error" ? (
        <Failed title="Dashboard not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : (
        <Overview fleet={fleet} issues={issues} open={open} />
      )}
    </Page>
  );
}

/** The problems in the inspector's state: as they are, one of them, or none. */
function shownIn(issues: Issues, state: FleetState): Issues {
  if (["all clear", "all safe", "new", "lookup failed"].includes(state)) return { critical: [], warnings: [] };
  if (state === "one warning") return { critical: [], warnings: issues.warnings.filter((issue) => issue.kind === "Node") };
  return issues;
}

function Overview({ fleet, issues, open }: { fleet: Fleet; issues: Issues; open: PageProps["open"] }) {
  const { state, scene, history, tracks } = fleet;
  const calm = !!scene.calm;
  const all = useMemo(() => withSafety(issues, history.safety), [issues, history]);
  const [retried, setRetried] = useState(false);
  const providers = useMemo(() => (state === "new" ? [] : outlooks(calm)), [state, calm]);
  const waiting = state === "loading";
  const notes: Record<string, ReactNode> = {};
  if (state === "one part failed" && !retried)
    notes.visitors = <NotLoaded what="Visitors" retry={() => setRetried(true)} />;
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
          <Table roomy label={critical ? "Critical issues" : "Warnings"} columns={issueColumns} rows={rows} rowId={(row) => row.id} detail={issueDetail} onOpen={(row) => open(row.to)} />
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
