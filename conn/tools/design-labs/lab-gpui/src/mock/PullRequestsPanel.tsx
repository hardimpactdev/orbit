// The list of pull requests (approved design, 2026-12-28): the panel `?panel=pull-requests`, and its bar and its rows,
// which Mission Control has under its overview (`mission-control/pull-requests/`). Measures are in `PullRequestsPanel.css`.
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { EmptyState } from "./EmptyState";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";
import { Button } from "./Button";
import { Menu } from "./Menu";
import { PanelBar, PanelBarButton, PanelBarDivider, PanelBarFilter, PanelBarGroup, PanelBarSearch } from "./PanelBar";
import { ConnectionStatus } from "./MissionControlConnection";
import { prProjectMark } from "./pullRequestBadge";
import { REVIEWS } from "./missionControlStatus";
import { StateBadge, toneOf } from "./StateIcon";
import {
  checksSummary,
  formatAge,
  PULL_REQUESTS,
  pullRequestId,
  type PullRequestRecord,
  lookOf,
  ordinal,
} from "./pullRequestFixture";
import { formatCount } from "./tasksFixture";
import "./PullRequestsPanel.css";

const isOpen = (pr: PullRequestRecord) => pr.state === "open" || pr.state === "draft";
const checksAre = (result: "passed" | "failed" | "running") => (pr: PullRequestRecord) =>
  pr.state === "open" && checksSummary(pr)?.result === result;

/** A choice under Open; the id is the view's `section` in the URL. */
export interface OpenView {
  readonly id: string;
  readonly label: string;
  readonly pill: string;
  readonly matches: (pr: PullRequestRecord) => boolean;
  /** It is chosen elsewhere, and in the menu only then. */
  readonly quiet?: boolean;
}
const openViews: readonly OpenView[] = [
  { id: "open", label: "All open", pill: "Open", matches: isOpen },
  { id: "in-progress", label: "In progress", pill: "In progress", matches: checksAre("running") },
  { id: "checks-passed", label: "Checks passed", pill: "Checks passed", matches: checksAre("passed") },
  { id: "checks-failed", label: "Checks failed", pill: "Checks failed", matches: checksAre("failed") },
  { id: "queued", label: "In merge queue", pill: "In merge queue", matches: (pr) => pr.queue !== undefined },
  { id: "draft", label: "Draft", pill: "Draft", matches: (pr) => pr.state === "draft" },
];

const stateLabels = { open: "Open", draft: "Draft", queued: "In merge queue", merged: "Merged", closed: "Closed" } as const;

/** Project or Author: every value with its open count, and a field to find one. */
function Filter({
  records,
  kind,
  icon,
  value,
  onChange,
}: {
  records: readonly PullRequestRecord[];
  kind: "project" | "author";
  icon: string;
  value: string | null;
  onChange: (value: string | null) => void;
}) {
  const name = kind === "project" ? "Project" : "Author";
  const counts = new Map<string, number>();
  for (const pr of records) counts.set(pr[kind], (counts.get(pr[kind]) ?? 0) + (isOpen(pr) ? 1 : 0));
  return (
    <Menu
      label={name}
      find={`Find ${kind}`}
      entries={[...counts]
        .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
        .map(([option, count]) => ({
          label: option,
          hint: String(count),
          checked: option === value,
          // The chosen value again lifts the filter.
          run: () => onChange(option === value ? null : option),
        }))}
    >
      {(opener) => (
        <PanelBarFilter
          className="pr-filter"
          icon={icon}
          name={name}
          used={value !== null}
          label={value === null ? `Filter by ${kind}` : `${name}: ${value}`}
          {...opener}
        >
          <span>{value ?? name}</span>
        </PanelBarFilter>
      )}
    </Menu>
  );
}

const Dot = () => (
  <i className="pr-list-dot" aria-hidden="true">
    ·
  </i>
);

/** `owner/repo · #number · author`. The owner shortens first, then the author, which then goes. */
function Where({ pr, width }: { pr: PullRequestRecord; width: number }) {
  const ref = useRef<HTMLSpanElement>(null);
  const [dropped, setDropped] = useState(false);
  // A new list width starts the fitting again
  useLayoutEffect(() => setDropped(false), [width]);
  // Drops the author when it still does not fit, before paint
  useLayoutEffect(() => {
    const line = ref.current;
    if (line && !dropped && line.scrollWidth > line.clientWidth) setDropped(true);
  });
  const [owner, repo] = pr.repo.split("/");
  return (
    <span className="pr-list-where" ref={ref} data-dropped={dropped || undefined}>
      <span className="pr-list-owner">{owner}</span>
      <span className="pr-list-repo">/{repo}</span>
      <Dot />
      <span className="pr-list-number">#{pr.number}</span>
      {!dropped && (
        <>
          <Dot />
          <span className="pr-list-author">{pr.author}</span>
        </>
      )}
    </span>
  );
}

function Row({ pr, width, marked, ended, onOpen, onPoint }: { pr: PullRequestRecord; width: number; marked: boolean; ended?: ((pr: PullRequestRecord) => string) | undefined; onOpen: () => void; onPoint?: ((pr: PullRequestRecord | undefined) => void) | undefined }) {
  const mark = prProjectMark(pr.project);
  const checks = checksSummary(pr);
  const facts: { key: string; node: ReactNode }[] = [];
  if (checks)
    facts.push({
      key: "checks",
      node: (
        <span
          className="pr-list-checks"
          data-state-tone={checks.failed ? toneOf("failed") : undefined}
          aria-label={checks.failed ? "Checks failed" : `${checks.passed} of ${checks.total} checks passed`}
        >
          <Icon name="checklist" />
          {checks.failed ? "Failures" : `${checks.passed}/${checks.total}`}
        </span>
      ),
    });
  if (pr.conflicts && isOpen(pr)) facts.push({ key: "conflicts", node: <span data-state-tone={toneOf("attention")}>Conflicts</span> });
  if (!isOpen(pr)) facts.push({ key: "end", node: <span>{ended?.(pr) ?? stateLabels[pr.state]}</span> });
  else if (pr.queue) facts.push({ key: "queue", node: <span>In merge queue · {ordinal(pr.queue)}</span> });
  else if (pr.review)
    facts.push({
      key: "review",
      node: <span data-state-tone={toneOf(REVIEWS[pr.review].state)}>{REVIEWS[pr.review].text}</span>,
    });
  return (
    <li
      data-marked={marked || undefined}
      {...(onPoint && { onPointerEnter: () => onPoint(pr), onPointerLeave: () => onPoint(undefined), onFocus: () => onPoint(pr), onBlur: () => onPoint(undefined) })}
    >
      <button
        type="button"
        className="pr-list-row"
        aria-label={`Open ${pullRequestId(pr)}: ${pr.title}`}
        onClick={onOpen}
      >
        <span className="pr-list-mark">
          <span className="mark pr-list-mark-monogram" data-tone={mark.tone ?? knownTones[pr.project]} aria-hidden="true">
            {[...pr.project][0]!.toUpperCase()}
          </span>
          <StateBadge state={lookOf(pr)} label={stateLabels[lookOf(pr)]} />
        </span>
        <span className="pr-list-title">{pr.title}</span>
        <span className="pr-list-age">{formatAge(pr.updated)}</span>
        <span className="pr-list-line">
          <Where pr={pr} width={width} />
          {facts.length > 0 && (
            <span className="pr-list-facts">
              {facts.map((fact) => (
                <span className="pr-list-fact" key={fact.key}>
                  <Dot />
                  {fact.node}
                </span>
              ))}
            </span>
          )}
        </span>
        <span className="pr-list-diff" aria-label={`${pr.added} lines added, ${pr.removed} removed`}>
          <span data-kind="added">+{formatCount(pr.added)}</span>
          <span data-kind="removed">−{formatCount(pr.removed)}</span>
        </span>
      </button>
    </li>
  );
}
/** `prProjectMark` gives the lab's own projects a fixed mark; here they take a tone as well. */
const knownTones: Record<string, number> = { Orbit: 6, Conn: 2 };

/** What the list is narrowed to beside its view. */
export interface PullRequestFilters {
  readonly query: string;
  readonly setQuery: (query: string) => void;
  readonly project: string | null;
  readonly setProject: (project: string | null) => void;
  readonly author: string | null;
  readonly setAuthor: (author: string | null) => void;
  /** How many of them are set, and what sets none. */
  readonly used: number;
  readonly clear: () => void;
  /** Whether one is there with them all, but for the view. */
  readonly finds: (pr: PullRequestRecord) => boolean;
}
export function usePullRequestFilters(): PullRequestFilters {
  const [query, setQuery] = useState("");
  const [project, setProject] = useState<string | null>(null);
  const [author, setAuthor] = useState<string | null>(null);
  const search = query.trim().toLowerCase();
  return {
    query,
    setQuery,
    project,
    setProject,
    author,
    setAuthor,
    used: [project !== null, author !== null, search !== ""].filter(Boolean).length,
    clear: () => {
      setQuery("");
      setProject(null);
      setAuthor(null);
    },
    finds: (pr) =>
      (project === null || pr.project === project) &&
      (author === null || pr.author === author) &&
      [pullRequestId(pr), pr.title, pr.author, pr.branch, pr.project].join(" ").toLowerCase().includes(search),
  };
}

/** The list's bar: Open with its views and Closed as a switch, the search, Project and Author. */
export function PullRequestTools({
  query,
  setQuery,
  project,
  setProject,
  author,
  setAuthor,
  used,
  clear,
  records,
  views,
  view,
  onView,
  width,
  line = true,
  only,
  end,
}: Omit<PullRequestFilters, "finds"> & {
  records: readonly PullRequestRecord[];
  views: readonly OpenView[];
  /** The `section` in the URL: `closed`, the id of a view, or empty for all open. */
  view: string;
  onView: (view: string) => void;
  width: number;
  line?: boolean;
  /** Filters that are only there while they are used. */
  only?: ReactNode;
  end?: ReactNode;
}) {
  const [lastOpen, setLastOpen] = useState("");
  const closed = view === "closed";
  // While the closed ones show, Open keeps its last choice, and with it its width
  if (!closed && view !== lastOpen) setLastOpen(view);
  const openView = views.find((option) => option.id === (closed ? lastOpen : view)) ?? views[0]!;
  const openCount = records.filter(openView.matches).length;
  // Where the CSS drops its word: first that of the one that is not chosen
  const wordTip = (name: string, chosen: boolean) => (width && width < (chosen ? 300 : 400) ? name : undefined);
  return (
    <PanelBar line={line} label="Pull request filters" className="pr-list-tools">
      <PanelBarGroup className="pr-list-views" role="group" aria-label="Pull request state">
        <Menu
          label="Open pull requests"
          align="start"
          entries={views.filter(({ quiet, id }) => !quiet || id === openView.id).map((option) => ({
            label: option.label,
            hint: String(records.filter(option.matches).length),
            checked: !closed && option.id === openView.id,
            run: () => onView(option.id === "open" ? "" : option.id),
          }))}
        >
          {(opener) => (
            <PanelBarButton
              icon="pull-request"
              caret
              aria-pressed={!closed}
              label={`${openView.pill}, ${openCount}`}
              data-tip={wordTip(openView.pill, !closed)}
              {...opener}
              // While the closed ones show, a press switches. The chevron, and what is right of it, opens the menu.
              onClick={(event) => {
                const caret = event.currentTarget.lastElementChild!.getBoundingClientRect();
                if (!closed || event.clientX >= caret.left) return;
                event.preventDefault();
                document.getElementById(opener.popoverTarget!)?.hidePopover();
                onView(openView.id === "open" ? "" : openView.id);
              }}
            >
              <span>{openView.pill}</span>
              <small>{openCount}</small>
            </PanelBarButton>
          )}
        </Menu>
        <PanelBarButton
          icon="pull-request-closed"
          label="Closed"
          aria-pressed={closed}
          data-tip={wordTip("Closed", closed)}
          onClick={() => onView("closed")}
        >
          <span>Closed</span>
        </PanelBarButton>
      </PanelBarGroup>
      <PanelBarSearch label="Search pull requests" placeholder="Search" value={query} onChange={setQuery} />
      <span className="pr-list-filters">
        <PanelBarGroup>
          <Filter records={records} kind="project" icon="folder-git" value={project} onChange={setProject} />
          <PanelBarDivider />
          <Filter records={records} kind="author" icon="user" value={author} onChange={setAuthor} />
          {only}
        </PanelBarGroup>
        {used >= 2 && (
          <PanelBarButton className="pr-list-clear" label="Clear" onClick={clear}>
            Clear
          </PanelBarButton>
        )}
        {end}
      </span>
    </PanelBar>
  );
}

/** The rows. `marked` are those that are pointed at elsewhere, and `ended` says how one ended where its state is too little. */
export const PullRequestRows = ({ rows, width, onOpen, marked, onPoint, ended }: { ended?: ((pr: PullRequestRecord) => string) | undefined; rows: readonly PullRequestRecord[]; width: number; onOpen: (id: string) => void; marked?: (pr: PullRequestRecord) => boolean; onPoint?: (pr: PullRequestRecord | undefined) => void }) => (
  <ul className="pr-list-rows">
    {rows.map((pr) => (
      <Row key={pullRequestId(pr)} pr={pr} width={width} marked={!!marked?.(pr)} ended={ended} onOpen={() => onOpen(pullRequestId(pr))} onPoint={onPoint} />
    ))}
  </ul>
);
export const NoPullRequests = ({ used, clear }: Pick<PullRequestFilters, "used" | "clear">) => (
  <div className="pr-list-empty">
    No matching pull requests
    {used > 0 && <Button onClick={clear}>Clear filters</Button>}
  </div>
);

export function PullRequestsPanel({
  onOpen,
  view,
  onView,
}: {
  onOpen: (id: string) => void;
  /** The `section` in the URL: `closed`, an `openViews` id, or empty for all open. */
  view: string;
  onView: (view: string) => void;
}) {
  const filters = usePullRequestFilters();
  const [width, setWidth] = useState(0);
  const root = useRef<HTMLElement>(null);
  const data = useLabChoice("Pull requests", "data", "List", [
    "list",
    "none",
    "signed out",
    "no CLI",
    "no server",
  ]);
  // Rows measure themselves again at a new width
  useLayoutEffect(() => {
    if (!root.current) return;
    const observer = new ResizeObserver(([entry]) => setWidth(Math.round(entry!.contentRect.width)));
    observer.observe(root.current);
    return () => observer.disconnect();
  }, [data]);
  // GPUI's texts: `pull_request/logic.rs` (unavailable reasons) and `pull_request/inbox.rs`.
  if (data === "none")
    return (
      <EmptyState icon="pull-request" title="No pull requests">
        Pull requests from this workspace's repositories show here.
      </EmptyState>
    );
  if (data === "signed out")
    return (
      <EmptyState icon="lock" title="Not signed in">
        Sign in to your source-control host to view pull requests.
      </EmptyState>
    );
  if (data === "no CLI")
    return (
      <EmptyState icon="terminal" title="Source-control CLI missing">
        The source-control CLI is not installed on this server.
      </EmptyState>
    );
  if (data === "no server")
    return (
      <EmptyState icon="unplug" title="Pull requests unavailable">
        Connect to a Conn server to browse pull requests.
      </EmptyState>
    );

  const openView = openViews.find(({ id }) => id === view) ?? openViews[0]!;
  const rows = PULL_REQUESTS.filter((pr) => (view === "closed" ? !isOpen(pr) : openView.matches(pr)) && filters.finds(pr)).sort((a, b) => a.updated - b.updated);
  return (
    <section className="pr-list" aria-label="Pull requests" ref={root}>
      <PullRequestTools {...filters} records={PULL_REQUESTS} views={openViews} view={view} onView={onView} width={width} end={<ConnectionStatus />} />
      {rows.length ? <PullRequestRows rows={rows} width={width} onOpen={onOpen} /> : <NoPullRequests {...filters} />}
    </section>
  );
}
