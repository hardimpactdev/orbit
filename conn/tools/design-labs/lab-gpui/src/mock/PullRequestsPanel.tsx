// The pull request overview (approved design, 2026-12-28), for `?panel=pull-requests` and Mission
// Control's Pull requests section. Measures are in `PullRequestsPanel.css`.
import { useId, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { EmptyState } from "./EmptyState";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";
import { prProjectMark } from "./pullRequestBadge";
import {
  checksSummary,
  formatAge,
  PULL_REQUESTS,
  pullRequestId,
  type PullRequestRecord,
} from "./pullRequestFixture";
import { formatCount } from "./tasksFixture";
import "./PullRequestsPanel.css";

const isOpen = (pr: PullRequestRecord) => pr.state === "open" || pr.state === "draft";
const checksAre = (result: "passed" | "failed" | "running") => (pr: PullRequestRecord) =>
  pr.state === "open" && checksSummary(pr)?.result === result;

/** The choices under Open; the id is the view's `section` in the URL. */
const openViews: readonly { id: string; label: string; pill: string; matches: (pr: PullRequestRecord) => boolean }[] = [
  { id: "open", label: "All open", pill: "Open", matches: isOpen },
  { id: "in-progress", label: "In progress", pill: "In progress", matches: checksAre("running") },
  { id: "checks-passed", label: "Checks passed", pill: "Checks passed", matches: checksAre("passed") },
  { id: "checks-failed", label: "Checks failed", pill: "Checks failed", matches: checksAre("failed") },
  { id: "draft", label: "Draft", pill: "Draft", matches: (pr) => pr.state === "draft" },
];

const badges = {
  open: { icon: "pull-request", label: "Open" },
  draft: { icon: "pull-request-draft", label: "Draft" },
  merged: { icon: "merge", label: "Merged" },
  closed: { icon: "pull-request-closed", label: "Closed" },
} as const;

const reviews = {
  approved: { label: "Approved", tone: "success" },
  "changes-requested": { label: "Changes requested", tone: "warning" },
  "review-required": { label: "Review required", tone: undefined },
} as const;

/** A 32px pill that opens a menu under it. */
function MenuPill({
  className,
  anchor,
  icon,
  active,
  label,
  menuLabel,
  children,
  menu,
}: {
  className?: string;
  anchor: string;
  icon?: string;
  active: boolean;
  label: string;
  menuLabel: string;
  children: ReactNode;
  menu: (close: () => void) => ReactNode;
}) {
  const id = useId();
  const popover = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  return (
    <>
      <button
        type="button"
        className={className ? `pr-list-pill ${className}` : "pr-list-pill"}
        data-active={active || undefined}
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        popoverTarget={id}
        style={{ anchorName: anchor } as CSSProperties}
      >
        {icon && <Icon name={icon} />}
        {children}
        <Icon name="chevron-down" />
      </button>
      <div
        id={id}
        ref={popover}
        popover="auto"
        className="pr-list-menu"
        role="menu"
        aria-label={menuLabel}
        style={{ positionAnchor: anchor } as CSSProperties}
        onToggle={(event) => setOpen(event.newState === "open")}
      >
        {open && menu(() => popover.current?.hidePopover())}
      </div>
    </>
  );
}

function MenuOption({
  label,
  count,
  checked,
  onSelect,
}: {
  label: string;
  count: number;
  checked: boolean;
  onSelect: () => void;
}) {
  return (
    <button type="button" role="menuitemradio" aria-checked={checked} onClick={onSelect}>
      <span className="pr-list-option">{label}</span>
      {checked && <Icon name="check" />}
      <span className="pr-list-count">{count}</span>
    </button>
  );
}

/** Project or Author: a find field and every value with its open count. */
function Filter({
  kind,
  icon,
  value,
  onChange,
}: {
  kind: "project" | "author";
  icon: string;
  value: string | null;
  onChange: (value: string | null) => void;
}) {
  const [find, setFind] = useState("");
  const name = kind === "project" ? "Project" : "Author";
  const counts = new Map<string, number>();
  for (const pr of PULL_REQUESTS) counts.set(pr[kind], (counts.get(pr[kind]) ?? 0) + (isOpen(pr) ? 1 : 0));
  const options = [...counts]
    .filter(([option]) => option.toLowerCase().includes(find.trim().toLowerCase()))
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
  return (
    <MenuPill
      className="pr-list-filter"
      anchor={`--pr-list-${kind}`}
      icon={icon}
      active={value !== null}
      label={value === null ? `Filter by ${kind}` : `${name}: ${value}`}
      menuLabel={name}
      menu={(close) => (
        <>
          <label className="pr-list-find">
            <Icon name="search" />
            <input
              autoFocus
              aria-label={`Find ${kind}`}
              placeholder={`Find ${kind}`}
              value={find}
              onChange={(event) => setFind(event.target.value)}
            />
          </label>
          <div className="pr-list-options">
            {options.map(([option, count]) => (
              <MenuOption
                key={option}
                label={option}
                count={count}
                checked={option === value}
                // The chosen value again lifts the filter.
                onSelect={() => {
                  onChange(option === value ? null : option);
                  setFind("");
                  close();
                }}
              />
            ))}
            {!options.length && <p>No matches</p>}
          </div>
        </>
      )}
    >
      <span className="pr-list-pill-label">{value ?? name}</span>
    </MenuPill>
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

function Row({ pr, width, onOpen }: { pr: PullRequestRecord; width: number; onOpen: () => void }) {
  const mark = prProjectMark(pr.project);
  const badge = badges[pr.state];
  const checks = checksSummary(pr);
  const facts: { key: string; node: ReactNode }[] = [];
  if (checks)
    facts.push({
      key: "checks",
      node: (
        <span
          className="pr-list-checks"
          aria-label={checks.failed ? "Checks failed" : `${checks.passed} of ${checks.total} checks passed`}
        >
          <Icon name="checklist" />
          {checks.failed ? "Failures" : `${checks.passed}/${checks.total}`}
        </span>
      ),
    });
  if (pr.conflicts && isOpen(pr)) facts.push({ key: "conflicts", node: <span data-tone="warning">Conflicts</span> });
  if (!isOpen(pr)) facts.push({ key: "end", node: <span>{badge.label}</span> });
  else if (pr.review)
    facts.push({
      key: "review",
      node: <span data-tone={reviews[pr.review].tone}>{reviews[pr.review].label}</span>,
    });
  return (
    <li>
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
          <span className="pr-list-badge" data-state={pr.state} role="img" aria-label={badge.label}>
            <Icon name={badge.icon} />
          </span>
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
  const [query, setQuery] = useState("");
  const [project, setProject] = useState<string | null>(null);
  const [author, setAuthor] = useState<string | null>(null);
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

  const closed = view === "closed";
  const openView = openViews.find((option) => option.id === view) ?? openViews[0]!;
  const search = query.trim().toLowerCase();
  const rows = PULL_REQUESTS.filter(
    (pr) =>
      (closed ? !isOpen(pr) : openView.matches(pr)) &&
      (project === null || pr.project === project) &&
      (author === null || pr.author === author) &&
      [pullRequestId(pr), pr.title, pr.author, pr.branch, pr.project].join(" ").toLowerCase().includes(search),
  ).sort((a, b) => a.updated - b.updated);
  const used = [project !== null, author !== null, search !== ""].filter(Boolean).length;
  function clear() {
    setQuery("");
    setProject(null);
    setAuthor(null);
  }
  return (
    <section className="pr-list" aria-label="Pull requests" ref={root}>
      <div className="pr-list-tools">
        <div className="pr-list-views">
          <MenuPill
            anchor="--pr-list-open"
            active={!closed}
            label={`${openView.pill}, ${PULL_REQUESTS.filter(openView.matches).length}`}
            menuLabel="Open pull requests"
            menu={(close) =>
              openViews.map((option) => (
                <MenuOption
                  key={option.id}
                  label={option.label}
                  count={PULL_REQUESTS.filter(option.matches).length}
                  checked={!closed && option.id === openView.id}
                  onSelect={() => {
                    onView(option.id === "open" ? "" : option.id);
                    close();
                  }}
                />
              ))
            }
          >
            <span className="pr-list-pill-label">{openView.pill}</span>
            <span className="pr-list-count">{PULL_REQUESTS.filter(openView.matches).length}</span>
          </MenuPill>
          <button
            type="button"
            className="pr-list-pill"
            data-active={closed || undefined}
            aria-pressed={closed}
            onClick={() => onView("closed")}
          >
            Closed
          </button>
        </div>
        <label className="pr-list-search">
          <Icon name="search" />
          <input
            type="search"
            aria-label="Search pull requests"
            placeholder="Search pull requests"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Escape") setQuery("");
            }}
          />
        </label>
        <div className="pr-list-filters">
          <Filter kind="project" icon="folder-git" value={project} onChange={setProject} />
          <Filter kind="author" icon="user" value={author} onChange={setAuthor} />
          {used >= 2 && (
            <button type="button" className="pr-list-clear" onClick={clear}>
              Clear
            </button>
          )}
        </div>
      </div>
      {rows.length ? (
        <ul className="pr-list-rows">
          {rows.map((pr) => (
            <Row key={pullRequestId(pr)} pr={pr} width={width} onOpen={() => onOpen(pullRequestId(pr))} />
          ))}
        </ul>
      ) : (
        <div className="pr-list-empty">
          No matching pull requests
          {used > 0 && (
            <button type="button" onClick={clear}>
              Clear filters
            </button>
          )}
        </div>
      )}
    </section>
  );
}
