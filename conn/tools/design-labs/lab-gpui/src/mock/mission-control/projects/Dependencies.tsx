// The dependencies of a project or of one instance: the source they were read from, what Swamp says about the
// reading, then its versions and its findings. Instances shows the same component.
import { useEffect, useRef, useState } from "react";
import { More } from "../../MissionControlProperties";
import { PanelBarSelector } from "../../PanelBar";
import {
  Failed,
  Loading,
  Menu,
  PanelBar,
  PanelBarTabs,
  Property,
  PropertyList,
  Status,
  Table,
  type Column,
} from "../shared";
import { useFixture } from "./useFixture";
import {
  dependencyResults,
  type DependencyFinding,
  type DependencyPackage,
  type DependencyResults,
} from "./dependencies";
import "./projects.css";

const PAGE = 40;
type View = "packages" | "findings";
const capital = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);

const relation = (entry: DependencyPackage) => (entry.direct ? "Direct" : "Transitive");
const packageColumns: readonly Column<DependencyPackage>[] = [
  { key: "name", label: "Package", cell: (p) => p.name, sort: (p) => p.name, flex: true },
  { key: "version", label: "Version", cell: (p) => p.version, sort: (p) => p.version, width: "16%" },
  { key: "relation", label: "Relation", cell: relation, sort: relation, from: 640, muted: true },
  { key: "origin", label: "Origin", cell: (p) => p.origin, sort: (p) => p.origin, from: 640, muted: true },
  { key: "scope", label: "Scope", cell: (p) => p.scopes.join(", "), sort: (p) => p.scopes.join(", "), from: 640, muted: true },
];

const evidence = (finding: DependencyFinding) =>
  [
    finding.kind,
    finding.current.join(", "),
    finding.advisories.join(", "),
    finding.reason,
    finding.group && `Group ${finding.group}`,
    finding.run && `Run ${finding.run}`,
  ]
    .filter(Boolean)
    .join(" · ");
const findingColumns: readonly Column<DependencyFinding>[] = [
  { key: "package", label: "Package", cell: (f) => f.package, sort: (f) => f.package, flex: true },
  { key: "target", label: "Target", cell: (f) => f.target ?? "No verified target", sort: (f) => f.target ?? "", from: 420 },
  {
    key: "state",
    label: "State",
    cell: (f) => (f.state === "blocked" ? <Status state="attention">Blocked</Status> : <Status>{capital(f.state)}</Status>),
    sort: (f) => f.state,
  },
  {
    key: "evidence",
    label: "Evidence",
    cell: (f) => <span data-tip={evidence(f)}>{evidence(f)}</span>,
    sort: evidence,
    from: 760,
    flex: true,
    muted: true,
  },
];

const STATES = [
  "ready",
  "loading",
  "error",
  "unavailable",
  "stale",
  "no report",
  "results changed",
  "more failed",
  "PR unknown",
  "no PR",
] as const;

/** The results as a state of the lab's inspector has them. */
function inState(results: DependencyResults, state: (typeof STATES)[number]): DependencyResults {
  if (state === "unavailable")
    return {
      ...results,
      availability: "unavailable",
      attempt: { status: "failed", errorCode: "swamp.unreachable" },
      reports: {},
      batch: { status: "unknown" },
    };
  if (state === "no report") return { ...results, sources: [], reports: {} };
  if (state === "stale")
    return {
      ...results,
      availability: "stale",
      sources: results.sources.map((source) => ({ ...source, freshness: "stale" })),
      reports: Object.fromEntries(Object.entries(results.reports).map(([id, report]) => [id, { ...report, stale: true }])),
    };
  if (state === "PR unknown")
    return { ...results, batch: { ...results.batch, status: "unknown", verifiedAt: "Dec 28, 2026, 18:40" } };
  if (state === "no PR") return { ...results, batch: { status: "absent" } };
  return results;
}

export function Dependencies({ project, instance }: { project: string; instance?: string }) {
  const [state, setState] = useFixture("dependenciesState", "Dependencies", STATES);
  if (state === "loading") return <Loading label="Loading Swamp dependencies…" />;
  if (state === "error")
    return (
      <Failed title="Dependencies not loaded" message="The Hub did not answer in time." retry={() => setState("ready")} />
    );
  return (
    <Results
      key={`${project} ${instance ?? ""}`}
      results={inState(dependencyResults(project, instance), state)}
      changed={state === "results changed"}
      moreFails={state === "more failed"}
      onRefresh={() => setState("ready")}
    />
  );
}

function Results({
  results,
  changed,
  moreFails,
  onRefresh,
}: {
  results: DependencyResults;
  /** A newer report came in while this one was read page by page. */
  changed: boolean;
  moreFails: boolean;
  onRefresh: () => void;
}) {
  const [sourceId, setSourceId] = useState("");
  const [view, setView] = useState<View>("packages");
  const [pages, setPages] = useState(1);
  const source = results.sources.find((entry) => entry.id === sourceId) ?? results.sources[0];
  const report = source && results.reports[source.id];
  const { attempt, batch } = results;
  const packages = report?.packages.slice(0, pages * PAGE) ?? [];
  const hasMore = view === "packages" && !!report && packages.length < report.packages.length;
  const troubled = results.availability !== "available" || !!attempt?.errorCode;
  const empty =
    results.availability === "unavailable"
      ? "Swamp dependency results are unavailable."
      : !report
        ? "No successful dependency observation is available."
        : view === "packages"
          ? "No packages in this report."
          : "No findings in this report.";
  const count = (all: number, shown = all) => (shown < all ? `${shown}/${all}` : all);
  return (
    <div className="mcx-projects-deps">
      <PanelBar label="Dependency source toolbar">
        <Menu
          label="Dependency source"
          align="start"
          entries={results.sources.map((entry) => ({
            label: entry.path,
            hint: `${entry.manager} · ${entry.freshness}`,
            checked: entry.id === source?.id,
            run: () => {
              setSourceId(entry.id);
              setPages(1);
            },
          }))}
        >
          {(opener) => (
            <PanelBarSelector
              icon="folder"
              label={`Dependency source: ${source?.path ?? "No source evidence"}`}
              name={source?.path ?? "No source evidence"}
              detail={source && `${source.manager} · ${source.freshness}`}
              disabled={!source}
              {...opener}
            />
          )}
        </Menu>
      </PanelBar>
      <PropertyList>
        <Property icon="activity" label="Swamp">
          <span className={!troubled ? "mc-cut" : results.availability === "stale" ? "mc-cut mc-warn" : "mc-cut mc-alarm"}>
            {[capital(results.availability), attempt?.status, attempt?.errorCode].filter(Boolean).join(" · ")}
          </span>
        </Property>
        {source?.errorCode && (
          <Property icon="warning" label="Source">
            <span className="mc-cut mc-warn">{source.errorCode}</span>
          </Property>
        )}
        {report && (
          <Property icon="search" label="Observation">
            <span className="mc-cut">{report.provenance}</span>
            {report.stale && <span className="mc-warn">Stale</span>}
          </Property>
        )}
        {report && (
          <Property icon="commit" label="Commit">
            <span className="mcx-projects-hash" data-tip={report.commit}>{report.commit.slice(0, 12)}</span>
            <More>{report.observedAt}</More>
          </Property>
        )}
        <Property icon="pull-request" label="Batch PR">
          <span>{batch.status === "absent" ? "None open (confirmed)" : capital(batch.status)}</span>
          {batch.number && (
            <a className="mc-property-link" href={batch.href} target="_blank" rel="noreferrer">
              {batch.status === "unknown" && "Last known "}#{batch.number}
            </a>
          )}
          {batch.number && (
            <More>
              Group {batch.group}
              {batch.status === "unknown" && batch.verifiedAt && ` · last verified ${batch.verifiedAt}`}
            </More>
          )}
        </Property>
      </PropertyList>
      {changed && (
        <p className="mcx-projects-say" role="alert">
          <span>Results changed.</span>
          <button
            type="button"
            className="mc-property-link"
            onClick={() => {
              setPages(1);
              onRefresh();
            }}
          >
            Refresh to continue
          </button>
        </p>
      )}
      <PanelBar label="Dependency report toolbar" className="mcx-projects-views">
        <PanelBarTabs<View>
          label="Dependency report view"
          active={view}
          onPick={setView}
          tabs={[
            { id: "packages", name: "Versions", count: report && count(report.packages.length, packages.length) },
            { id: "findings", name: "Findings", count: report && count(report.findings.length) },
          ]}
        />
      </PanelBar>
      <div className="mcx-projects-report">
        {view === "packages" ? (
          <Table
            key={source?.id}
            label="Versions"
            roomy
            columns={packageColumns}
            rows={packages}
            rowId={(entry) => entry.id}
            detail={(entry) => [relation(entry), entry.scopes.join(", "), entry.origin].join(" · ")}
            empty={empty}
          />
        ) : (
          <Table
            key={source?.id}
            label="Findings"
            roomy
            columns={findingColumns}
            rows={report?.findings ?? []}
            rowId={(finding) => finding.id}
            detail={(finding) => `${finding.target ?? "No verified target"} · ${evidence(finding)}`}
            empty={empty}
          />
        )}
        {hasMore && !changed && <MoreRows fails={moreFails} shown={pages} onMore={() => setPages(pages + 1)} />}
      </div>
    </div>
  );
}

/** The end of a list that has more: it asks for the next page as soon as it is seen. */
export function MoreRows({ shown, fails, onMore }: { shown: number; fails: boolean; onMore: () => void }) {
  const end = useRef<HTMLParagraphElement>(null);
  const [failed, setFailed] = useState(false);
  const [tries, setTries] = useState(0);
  const latest = useRef(onMore);
  latest.current = onMore;
  // Loads the next page when the reader comes near the end
  useEffect(() => {
    let timer = 0;
    const observer = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      timer = window.setTimeout(() => (fails && !tries ? setFailed(true) : latest.current()), 500);
    });
    observer.observe(end.current!);
    return () => {
      observer.disconnect();
      clearTimeout(timer);
    };
  }, [shown, fails, tries]);
  return (
    <p ref={end} className="mcx-projects-say" role={failed ? "alert" : "status"}>
      {failed ? (
        <>
          <span>Could not load more.</span>
          <button
            type="button"
            className="mc-property-link"
            onClick={() => {
              setFailed(false);
              setTries(tries + 1);
            }}
          >
            Try again
          </button>
        </>
      ) : (
        "Loading…"
      )}
    </p>
  );
}
