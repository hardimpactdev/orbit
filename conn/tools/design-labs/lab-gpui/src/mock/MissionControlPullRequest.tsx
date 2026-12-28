// Mission Control's pull request page: a port of the shipped pull request panel's detail view
// (`apps/gpui/panels/pull-request/src/components`: DetailView, ChecksTab, TimelineTab, CodeTab,
// ReviewThread, ReactionsBar). Same order, labels and rules; edits stay in the page.
import { useEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { StatusRing } from "../../../lab-ios/src/components/Icon";
import { Icon, Tool } from "./Icon";
import {
  checksSummary,
  findPullRequest,
  formatAge,
  PULL_REQUESTS,
  type CheckRun,
  type CheckStatus,
  type PullRequestComment,
  type PullRequestRecord,
  type PullRequestThread,
} from "./pullRequestFixture";
import "./DetailTabs.css";
import "./MissionControlPullRequest.css";

const SECTIONS = [
  { id: "description", label: "Description" },
  { id: "checks", label: "Checks" },
  { id: "timeline", label: "Timeline" },
  { id: "code", label: "Code" },
] as const;
type Section = (typeof SECTIONS)[number]["id"];

/** The states the State inspector switches between, by the pull request that shows each. */
export const PULL_REQUEST_STATES = {
  running: "example-org/orbit#4890",
  ready: "example-org/orbit#4879",
  failing: "example-studio/relay#318",
  conflicts: "example-org/orbit#4882",
  draft: "example-labs/ledger#54",
  merged: "example-org/atlas#211",
  long: "example-research-collective/harbor-search-service#88",
} as const;

const mergeMethods = ["squash", "merge", "rebase"] as const;
type MergeMethod = (typeof mergeMethods)[number];
const mergeLabels: Record<MergeMethod, string> = { squash: "Squash", merge: "Merge", rebase: "Rebase" };

const reactionOptions = ["👍", "👎", "😄", "🎉", "😕", "❤️", "🚀", "👀"];

/** Closes a popover on a press outside it or on Escape (`useDismiss`). */
function useDismiss(open: boolean, ref: RefObject<HTMLElement | null>, onDismiss: () => void) {
  const dismiss = useRef(onDismiss);
  dismiss.current = onDismiss;
  // Listens on the document while the popover is open
  useEffect(() => {
    if (!open) return;
    const press = (event: PointerEvent) => {
      if (event.target instanceof Node && !ref.current?.contains(event.target)) dismiss.current();
    };
    const key = (event: KeyboardEvent) => {
      if (event.key === "Escape") dismiss.current();
    };
    document.addEventListener("pointerdown", press, true);
    document.addEventListener("keydown", key);
    return () => {
      document.removeEventListener("pointerdown", press, true);
      document.removeEventListener("keydown", key);
    };
  }, [open, ref]);
}

/** A tool with a menu under it. */
function MenuTool({
  icon,
  label,
  menuLabel,
  className = "mc-pr-menu",
  align,
  children,
}: {
  icon: string;
  label: string;
  menuLabel: string;
  className?: string;
  align?: "start";
  children: (close: () => void) => ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const close = () => setOpen(false);
  useDismiss(open, ref, close);
  return (
    <div className="mc-pr-anchor" ref={ref}>
      <Tool icon={icon} label={label} aria-haspopup="menu" aria-expanded={open} onClick={() => setOpen(!open)} />
      {open && (
        <div className={className} data-align={align} role="menu" aria-label={menuLabel}>
          {children(close)}
        </div>
      )}
    </div>
  );
}

function Counts({ added, removed }: { added: number; removed: number }) {
  return (
    <span className="mc-pr-counts">
      <b>+{added}</b>
      <b>−{removed}</b>
    </span>
  );
}

function MetaRow({ icon, label, children }: { icon: string; label: string; children: ReactNode }) {
  return (
    <div>
      <dt>
        <Icon name={icon} />
        {label}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

export function MarkdownBody({ content, emptyText }: { content: string; emptyText?: string }) {
  if (!content.trim())
    return emptyText ? (
      <div className="mc-pr-markdown">
        <p className="mc-pr-markdown-empty">{emptyText}</p>
      </div>
    ) : null;
  return (
    <div className="mc-pr-markdown">
      <Markdown remarkPlugins={[remarkGfm]}>{content}</Markdown>
    </div>
  );
}

export function Reactions({ reactions = [] }: { reactions?: PullRequestComment["reactions"] }) {
  const [own, setOwn] = useState<Record<string, boolean>>({});
  const count = (emoji: string) => {
    const saved = reactions.find((reaction) => reaction.emoji === emoji);
    const mine = own[emoji] ?? saved?.mine ?? false;
    return { mine, count: (saved?.count ?? 0) + Number(mine) - Number(saved?.mine ?? false) };
  };
  const toggle = (emoji: string) => setOwn({ ...own, [emoji]: !count(emoji).mine });
  return (
    <div className="mc-pr-reactions">
      {reactionOptions
        .filter((emoji) => count(emoji).count > 0)
        .map((emoji) => (
          <button
            key={emoji}
            type="button"
            className="mc-pr-reaction"
            aria-pressed={count(emoji).mine}
            onClick={() => toggle(emoji)}
          >
            <span>{emoji}</span>
            <span>{count(emoji).count}</span>
          </button>
        ))}
      <MenuTool
        icon="react"
        label="Add reaction"
        menuLabel="Reactions"
        className="mc-pr-menu mc-pr-reaction-picker"
        align="start"
      >
        {(close) =>
          reactionOptions.map((emoji) => (
            <button
              key={emoji}
              type="button"
              role="menuitemcheckbox"
              aria-checked={count(emoji).mine}
              aria-pressed={count(emoji).mine}
              onClick={() => {
                toggle(emoji);
                close();
              }}
            >
              {emoji}
            </button>
          ))
        }
      </MenuTool>
    </div>
  );
}

function ReviewThread({
  thread,
  showPath,
  onJump,
}: {
  thread: PullRequestThread;
  showPath: boolean;
  onJump?: (path: string) => void;
}) {
  const location = `${thread.path}:${thread.line}`;
  return (
    <>
      <div className="mc-pr-thread-head">
        {showPath ? (
          <button
            type="button"
            className="mc-pr-thread-path"
            data-tip={`Show ${thread.path} in the changed files`}
            onClick={() => onJump?.(thread.path)}
          >
            {location}
          </button>
        ) : (
          <strong className="mc-pr-muted">Line {thread.line}</strong>
        )}
        {thread.outdated && <span className="mc-pr-thread-tag">Outdated</span>}
        {thread.resolved && (
          <span className="mc-pr-thread-tag" data-tone="success">
            Resolved
          </span>
        )}
        {!showPath && (
          <button type="button" className="mc-pr-thread-resolve" aria-label={`Open ${location} in Code`}>
            <Icon name="file-code" />
            Open in Code
          </button>
        )}
      </div>
      {thread.comments.map((comment) => (
        <div key={comment.id} className="mc-pr-thread-comment">
          <strong>{comment.author}</strong>
          <small className="mc-pr-inline-time">{formatAge(comment.minutesAgo)}</small>
          <MarkdownBody content={comment.body} />
          <Reactions reactions={comment.reactions} />
        </div>
      ))}
    </>
  );
}

/** `8s`, `1m 12s` (`checkDuration`). */
const duration = (seconds: number) =>
  seconds < 60 ? `${seconds}s` : `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
const checkFilters = ["All", "Passed", "Running", "Queued", "Failed", "Skipped"] as const;

export function Checks({ checks }: { checks: readonly CheckRun[] }) {
  const [filter, setFilter] = useState<"All" | CheckStatus>("All");
  const having = (status: "All" | CheckStatus) =>
    status === "All" ? checks : checks.filter((check) => check.status === status);
  const visible = having(filter);
  const summary =
    filter === "All"
      ? `${having("Passed").length} of ${checks.length} checks passed`
      : `${visible.length} of ${checks.length} checks ${filter.toLowerCase()}`;
  return (
    <section className="mc-pr-activity" aria-label="Checks">
      <div className="mc-pr-toolbar">
        <div className="mc-pr-activity-heading">
          <strong>Checks</strong>
          <small>{checks.length ? summary : "No checks reported"}</small>
        </div>
        {having("Failed").length > 0 && (
          <button type="button">
            <Icon name="ai" />
            Fix failing checks
          </button>
        )}
        {checks.length > 0 && (
          <MenuTool icon="filter" label="Filter checks" menuLabel="Check status" className="mc-pr-check-filter">
            {(close) =>
              checkFilters
                .filter((option) => having(option).length > 0)
                .map((option) => (
                  <button
                    key={option}
                    type="button"
                    aria-pressed={option === filter}
                    onClick={() => {
                      setFilter(option);
                      close();
                    }}
                  >
                    {option} · {having(option).length}
                    {option === filter && <Icon name="check" />}
                  </button>
                ))
            }
          </MenuTool>
        )}
      </div>
      {checks.length ? (
        <div className="mc-pr-activity-body">
          {visible.map((check) => (
            <button key={check.name} type="button" className="mc-pr-check-row" data-tip={`Open ${check.name} details`}>
              <span
                className="mc-pr-check-indicator"
                data-status={check.status}
                role="img"
                aria-label={check.status}
              >
                {check.status === "Passed" || check.status === "Failed" ? (
                  <Icon name={check.status === "Passed" ? "check-circle" : "error-circle"} />
                ) : (
                  <StatusRing spinning={check.status === "Running"} />
                )}
              </span>
              <span className="mc-pr-check-name">{check.name}</span>
              {check.required && <small className="mc-pr-check-required">Required</small>}
              <small className="mc-pr-check-duration">
                {check.status === "Queued" ? "—" : check.seconds !== undefined ? duration(check.seconds) : ""}
              </small>
            </button>
          ))}
        </div>
      ) : (
        <p className="mc-pr-unavailable">No CI checks reported yet.</p>
      )}
    </section>
  );
}

/** The closing line: the checks' result while open, else the pull request's state. */
function statusLine(pr: PullRequestRecord) {
  if (pr.state !== "open") return stateLabels[pr.state];
  const checks = checksSummary(pr);
  if (!checks) return "Open";
  return { failed: "Checks failed", running: "Checks running", passed: "Checks passed" }[checks.result];
}

export function Timeline({
  pr,
  onJump,
  renderIcon = (name) => <Icon name={name} />,
}: {
  pr: PullRequestRecord;
  onJump: (path: string) => void;
  /** Draws an event's sign; `isState` marks the closing line. */
  renderIcon?: (name: string, isState: boolean) => ReactNode;
}) {
  const [filter, setFilter] = useState<"all" | "unresolved" | "comments" | "commits">("all");
  const [newestFirst, setNewestFirst] = useState(false);
  const [draft, setDraft] = useState("");
  const [sent, setSent] = useState<PullRequestComment[]>([]);
  const comments = [...(pr.comments ?? []), ...sent];
  const threads = pr.threads ?? [];
  const unresolved = threads.filter((thread) => !thread.resolved);
  const commits = pr.commits ?? [];
  const events: { key: string; minutesAgo: number; icon: string; content: ReactNode }[] = [];
  if (filter === "all")
    events.push({
      key: "opened",
      minutesAgo: pr.created,
      icon: "pull-request",
      content: (
        <>
          <strong>{pr.author}</strong> opened {pr.state === "draft" ? "a draft pull request" : "the pull request"}.
        </>
      ),
    });
  if (filter === "all" || filter === "comments")
    for (const comment of comments)
      events.push({
        key: `comment:${comment.id}`,
        minutesAgo: comment.minutesAgo,
        icon: "comment-text",
        content: (
          <>
            <strong>{comment.author}</strong>
            {comment.review && <span className="mc-pr-muted"> · {comment.review}</span>}
            <small className="mc-pr-inline-time">{formatAge(comment.minutesAgo)}</small>
            <MarkdownBody content={comment.body} />
            <Reactions reactions={comment.reactions} />
          </>
        ),
      });
  if (filter === "all" || filter === "unresolved")
    for (const thread of filter === "all" ? threads : unresolved)
      events.push({
        key: `thread:${thread.id}`,
        minutesAgo: thread.comments[0]!.minutesAgo,
        icon: "thread",
        content: <ReviewThread thread={thread} showPath onJump={onJump} />,
      });
  if (filter === "all" || filter === "commits")
    for (const commit of commits)
      events.push({
        key: `commit:${commit.sha}`,
        minutesAgo: commit.minutesAgo,
        icon: "commit",
        content: (
          <>
            <strong>{commit.title}</strong>
            <small>
              <code className="mc-pr-sha">{commit.sha.slice(0, 7)}</code> · {formatAge(commit.minutesAgo)}
            </small>
          </>
        ),
      });
  events.sort((a, b) => b.minutesAgo - a.minutesAgo);
  if (filter === "all")
    events.push({
      key: "status",
      minutesAgo: 0,
      icon: pr.state === "merged" ? "merge" : "clock",
      content: (
        <>
          <strong>{statusLine(pr)}</strong>
          <small>{formatAge(pr.updated)}</small>
        </>
      ),
    });
  if (newestFirst) events.reverse();
  const plural = (count: number, word: string) => `${count} ${word}${count === 1 ? "" : "s"}`;
  const options = [
    { id: "all", label: "All" },
    { id: "unresolved", label: `Unresolved · ${unresolved.length}` },
    { id: "comments", label: `Comments · ${comments.length}` },
    { id: "commits", label: `Commits · ${commits.length}` },
  ] as const;
  function send() {
    const body = draft.trim();
    if (!body) return;
    setSent([...sent, { id: `sent-${sent.length}`, author: "you", body, minutesAgo: 0 }]);
    setDraft("");
  }
  return (
    <section className="mc-pr-activity" aria-label="Pull request timeline">
      {(threads.length > 0 || commits.length > 0 || filter !== "all") && (
        <div className="mc-pr-toolbar">
          <div className="mc-pr-activity-heading">
            <strong>Timeline</strong>
            <small>
              {[
                plural(comments.length, "comment"),
                unresolved.length > 0 && plural(unresolved.length, "unresolved thread"),
                plural(commits.length, "commit"),
              ]
                .filter(Boolean)
                .join(" · ")}
            </small>
          </div>
          {unresolved.length > 0 && (
            <button type="button">
              <Icon name="ai" />
              Fix comments
            </button>
          )}
          <MenuTool icon="filter" label="Filter timeline" menuLabel="Timeline events" className="mc-pr-check-filter">
            {(close) =>
              options.map((option) => (
                <button
                  key={option.id}
                  type="button"
                  aria-pressed={option.id === filter}
                  onClick={() => {
                    setFilter(option.id);
                    close();
                  }}
                >
                  {option.label}
                  {option.id === filter && <Icon name="check" />}
                </button>
              ))
            }
          </MenuTool>
        </div>
      )}
      <div className="mc-pr-activity-body mc-pr-timeline">
        <button type="button" className="mc-pr-timeline-order" onClick={() => setNewestFirst(!newestFirst)}>
          {newestFirst ? "Newest first" : "Oldest first"}
          <Icon name="device-rotate" />
        </button>
        {events.length ? (
          <ol className="mc-pr-events">
            {events.map((event) => (
              <li key={event.key}>
                {renderIcon(event.icon, event.key === "status")}
                <div>{event.content}</div>
              </li>
            ))}
          </ol>
        ) : (
          <p className="mc-pr-muted">
            {filter === "unresolved" ? "All review threads are resolved." : "Nothing to show yet."}
          </p>
        )}
      </div>
      <div className="mc-pr-composer">
        <textarea
          rows={2}
          className="mc-pr-field"
          aria-label="Comment"
          placeholder="Leave a comment"
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
              event.preventDefault();
              send();
            }
          }}
        />
        <div className="mc-pr-composer-actions">
          <small>⌘↵ to send</small>
          <button
            type="button"
            className="mc-pr-pill"
            data-size="small"
            data-variant="primary"
            disabled={!draft.trim()}
            onClick={send}
          >
            <Icon name="send" />
            Comment
          </button>
        </div>
      </div>
    </section>
  );
}

export function Code({
  pr,
  file,
  onFile,
}: {
  pr: PullRequestRecord;
  file: string;
  onFile: (path: string) => void;
}) {
  const [filter, setFilter] = useState("");
  const [treeOpen, setTreeOpen] = useState(true);
  const [viewed, setViewed] = useState<readonly string[]>([]);
  const files = pr.files ?? [];
  if (!files.length) return <p className="mc-pr-unavailable">No changed files.</p>;
  const listed = files.filter((entry) => entry.path.toLowerCase().includes(filter.trim().toLowerCase()));
  const active = files.find((entry) => entry.path === file) ?? listed[0];
  const threadsOn = (path: string) => (pr.threads ?? []).filter((thread) => thread.path === path);
  const threads = active ? threadsOn(active.path) : [];
  return (
    <section className="mc-pr-code-section" aria-label="Pull request code">
      <div className="mc-pr-toolbar">
        <strong>
          {files.length} changed {files.length === 1 ? "file" : "files"}
        </strong>
        <span>
          {viewed.length}/{files.length} viewed
        </span>
        <div className="mc-pr-tools">
          <Tool
            icon="files"
            label="Show changed file list"
            aria-pressed={treeOpen}
            onClick={() => setTreeOpen(!treeOpen)}
          />
        </div>
      </div>
      <div className="mc-pr-code">
        {treeOpen && (
          <nav className="mc-pr-files" aria-label="Changed files">
            {files.length > 6 && (
              <label className="search mc-pr-files-filter">
                <Icon name="search" />
                <input
                  type="search"
                  aria-label="Filter changed files"
                  placeholder="Filter files"
                  value={filter}
                  onChange={(event) => setFilter(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Escape") setFilter("");
                  }}
                />
              </label>
            )}
            {listed.map((entry) => {
              const open = threadsOn(entry.path).filter((thread) => !thread.resolved).length;
              return (
                <button
                  key={entry.path}
                  type="button"
                  aria-label={`Show ${entry.path}`}
                  data-tip={entry.path}
                  aria-pressed={entry === active}
                  onClick={() => onFile(entry.path)}
                >
                  <Icon name={viewed.includes(entry.path) ? "check" : "file-diff"} />
                  <span dir="rtl">
                    <bdi>{entry.path}</bdi>
                  </span>
                  {open > 0 && (
                    <span className="mc-pr-file-threads" data-tip={`${open} unresolved`}>
                      <Icon name="thread" />
                      {open}
                    </span>
                  )}
                  <Counts added={entry.added} removed={entry.removed} />
                </button>
              );
            })}
            {!listed.length && <p className="mc-pr-unavailable">No files match.</p>}
          </nav>
        )}
        <div className="mc-pr-file">
          {active ? (
            <>
              <div className="mc-pr-file-head">
                <strong>{active.path}</strong>
                <small>{active.change}</small>
                <label>
                  <input
                    type="checkbox"
                    checked={viewed.includes(active.path)}
                    onChange={() =>
                      setViewed(
                        viewed.includes(active.path)
                          ? viewed.filter((path) => path !== active.path)
                          : [...viewed, active.path],
                      )
                    }
                  />{" "}
                  Viewed
                </label>
              </div>
              {/* The panel draws no patch: the file opens in Conn's own Code view. */}
              <div className="mc-pr-patch-note">
                <button type="button" className="mc-pr-pill" data-size="small" data-variant="primary">
                  <Icon name="file-code" />
                  Open in Code
                </button>
              </div>
              {threads.length > 0 && (
                <div className="mc-pr-inline-threads">
                  <h4>Review threads on this file</h4>
                  {threads.map((thread) => (
                    <div key={thread.id} className="mc-pr-inline-thread">
                      <ReviewThread thread={thread} showPath={false} />
                    </div>
                  ))}
                </div>
              )}
            </>
          ) : (
            <p className="mc-pr-unavailable">No changed files.</p>
          )}
        </div>
      </div>
    </section>
  );
}

const stateLabels = { open: "Open", draft: "Draft", merged: "Merged", closed: "Closed" } as const;

/** The merge pill and its method menu; merging asks once more on the pill itself. */
function MergeControl() {
  const [method, setMethod] = useState<MergeMethod>("squash");
  const [open, setOpen] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useDismiss(open || confirming, ref, () => {
    setOpen(false);
    setConfirming(false);
  });
  return (
    <div className="mc-pr-merge mc-pr-anchor" ref={ref} data-confirm={confirming || undefined}>
      <button
        type="button"
        data-tip={`${mergeLabels[method]} pull request`}
        onClick={() => {
          setOpen(false);
          setConfirming(!confirming);
        }}
      >
        <Icon name="merge" />
        {confirming ? `Confirm ${method}?` : mergeLabels[method]}
      </button>
      <button
        type="button"
        aria-label="Choose merge method"
        aria-expanded={open}
        onClick={() => {
          setConfirming(false);
          setOpen(!open);
        }}
      >
        <Icon name="chevron-down" />
      </button>
      {open && (
        <div className="mc-pr-menu" role="menu" aria-label="Merge method">
          {mergeMethods.map((option) => (
            <button
              key={option}
              type="button"
              role="menuitemradio"
              aria-checked={option === method}
              onClick={() => {
                setMethod(option);
                setOpen(false);
              }}
            >
              {mergeLabels[option]}
              {option === method && <Icon name="check" />}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

interface MenuAction {
  readonly label: string;
  readonly danger?: boolean;
  /** Asks for a second press with this text. */
  readonly confirm?: string;
  readonly run?: () => void;
}
function ActionsMenu({ actions, close }: { actions: readonly MenuAction[]; close: () => void }) {
  const [confirming, setConfirming] = useState<string | null>(null);
  return actions.map((action) => (
    <button
      key={action.label}
      type="button"
      role="menuitem"
      data-danger={action.danger || undefined}
      data-confirm={confirming === action.label || undefined}
      onClick={() => {
        if (action.confirm && confirming !== action.label) return setConfirming(action.label);
        close();
        action.run?.();
      }}
    >
      {confirming === action.label ? action.confirm : action.label}
    </button>
  ));
}

/** A menu of values to switch on and off: labels or requested reviewers. */
function PickMenu({
  title,
  options,
  chosen,
  onToggle,
}: {
  title: string;
  options: readonly { name: string; color?: string }[];
  chosen: readonly string[];
  onToggle: (name: string) => void;
}) {
  return (
    <>
      <div className="mc-pr-menu-label">{title}</div>
      <div className="mc-pr-menu-scroll">
        {options.map((option) => (
          <button
            key={option.name}
            type="button"
            role="menuitemcheckbox"
            aria-checked={chosen.includes(option.name)}
            onClick={() => onToggle(option.name)}
          >
            <span className="mc-pr-menu-item-label">
              {option.color && <span className="mc-pr-label-dot" style={{ backgroundColor: `#${option.color}` }} />}
              {option.name}
            </span>
            {chosen.includes(option.name) && <Icon name="check" />}
          </button>
        ))}
      </div>
    </>
  );
}
const toggled = (list: readonly string[], name: string) =>
  list.includes(name) ? list.filter((entry) => entry !== name) : [...list, name];
const allLabels = [
  ...new Map(PULL_REQUESTS.flatMap((pr) => pr.labels).map((entry) => [entry.name, entry])).values(),
].sort((a, b) => a.name.localeCompare(b.name));
const allReviewers = [...new Set(PULL_REQUESTS.flatMap((pr) => pr.reviewers))].sort();

export function MissionControlPullRequest(props: {
  id: string;
  section: string;
  file: string;
  onSection: (section: string, file?: string) => void;
  onBack: () => void;
}) {
  const pr = findPullRequest(props.id);
  if (!pr)
    return (
      <div className="mc-pr-scroll">
        <section className="mc-pr">
          <Breadcrumb label={props.id} onBack={props.onBack} />
          <p className="mc-pr-unavailable">Pull request unavailable in this preview.</p>
        </section>
      </div>
    );
  return <PullRequestPage key={props.id} {...props} pr={pr} />;
}

function Breadcrumb({ label, onBack, children }: { label: string; onBack: () => void; children?: ReactNode }) {
  return (
    <nav className="mc-pr-nav" aria-label="Pull request breadcrumb">
      <button type="button" className="mc-pr-back" onClick={onBack}>
        <Icon name="chevron-left" /> Pull requests
      </button>
      <span aria-hidden="true">/</span>
      <span aria-current="page">{label}</span>
      {children}
    </nav>
  );
}

function PullRequestPage({
  pr,
  section,
  file,
  onSection,
  onBack,
}: {
  pr: PullRequestRecord;
  section: string;
  file: string;
  onSection: (section: string, file?: string) => void;
  onBack: () => void;
}) {
  const [condensed, setCondensed] = useState(false);
  const [copy, setCopy] = useState<"Copy branch" | "Branch copied" | "Copy unavailable">("Copy branch");
  const [title, setTitle] = useState(pr.title);
  const [body, setBody] = useState(pr.body);
  const [titleDraft, setTitleDraft] = useState<string | null>(null);
  const [bodyDraft, setBodyDraft] = useState<string | null>(null);
  const [labels, setLabels] = useState<readonly string[]>(() => pr.labels.map((entry) => entry.name));
  const [reviewers, setReviewers] = useState(pr.reviewers);
  const active: Section = SECTIONS.find((entry) => entry.id === section)?.id ?? "description";
  const isOpen = pr.state === "open" || pr.state === "draft";
  const failing = checksSummary(pr)?.failed ?? 0;
  const unresolved = (pr.threads ?? []).filter((thread) => !thread.resolved).length;

  const actions: MenuAction[] = [
    {
      label: "Edit title",
      run: () => {
        setTitleDraft(title);
        setCondensed(false);
      },
    },
    {
      label: "Edit description",
      run: () => {
        setBodyDraft(body);
        onSection("description");
      },
    },
  ];
  if (pr.state === "draft") actions.push({ label: "Mark ready for review" });
  if (pr.state === "open") actions.push({ label: "Convert to draft" });
  if (isOpen && pr.behindBy) actions.push({ label: "Update branch (merge)" }, { label: "Update branch (rebase)" });
  if (isOpen) actions.push({ label: pr.autoMerge ? "Disable auto-merge" : "Enable auto-merge (squash)" });
  if (isOpen) actions.push({ label: "Close pull request", danger: true, confirm: "Click again to confirm close" });
  if (pr.state === "closed") actions.push({ label: "Reopen pull request" });
  if (pr.state === "merged") actions.push({ label: "Revert pull request", confirm: "Click again to confirm revert" });
  if (!isOpen) actions.push({ label: "Delete branch", danger: true, confirm: "Click again to delete branch" });

  const mergeStatus: { text: string; tone?: "error" | "warning" }[] = [];
  if (isOpen && pr.conflicts) mergeStatus.push({ text: "Conflicts with main", tone: "error" });
  if (isOpen && pr.autoMerge) mergeStatus.push({ text: "Auto-merge (squash) enabled" });
  if (isOpen && pr.behindBy) mergeStatus.push({ text: `Behind main by ${pr.behindBy}`, tone: "warning" });

  return (
    <div className="mc-pr-scroll">
      <section className="mc-pr" aria-label={`Pull request #${pr.number}`}>
        <Breadcrumb label={`#${pr.number}`} onBack={onBack}>
          <div className="mc-pr-nav-end">
            {pr.state === "open" && <MergeControl />}
            <div className="panel-tools">
              <Tool icon="refresh" label="Refresh pull request" />
              <Tool icon="external-link" label="Open in browser" />
              <MenuTool icon="more-horizontal" label="Pull request actions" menuLabel="Pull request actions">
                {(close) => <ActionsMenu actions={actions} close={close} />}
              </MenuTool>
            </div>
          </div>
        </Breadcrumb>
        <div className="mc-pr-title">
          {titleDraft === null ? (
            <h2 data-tip={title}>{title}</h2>
          ) : (
            <form
              className="mc-pr-edit-row"
              onSubmit={(event) => {
                event.preventDefault();
                if (titleDraft.trim()) setTitle(titleDraft.trim());
                setTitleDraft(null);
              }}
            >
              <input
                type="text"
                className="mc-pr-field"
                aria-label="Pull request title"
                value={titleDraft}
                autoFocus
                onChange={(event) => setTitleDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Escape") setTitleDraft(null);
                }}
              />
              <button type="submit" className="mc-pr-pill" data-size="small" data-variant="primary">
                Save
              </button>
              <Tool icon="close" label="Cancel editing" onClick={() => setTitleDraft(null)} />
            </form>
          )}
          <span className="mc-pr-state" data-state={stateLabels[pr.state]}>
            {stateLabels[pr.state]}
          </span>
          <Tool
            label={condensed ? "Show details" : "Hide details"}
            icon={condensed ? "chevron-down" : "chevron-up"}
            aria-expanded={!condensed}
            onClick={() => setCondensed(!condensed)}
          />
        </div>
        {!condensed && (
          <dl className="mc-pr-meta">
            <MetaRow icon="folder-git" label="Repository">
              {pr.repo}
            </MetaRow>
            <MetaRow icon="agent" label="Author">
              {pr.author}
            </MetaRow>
            <MetaRow icon="clock" label="Updated at">
              {formatAge(pr.updated)}
            </MetaRow>
            <MetaRow icon="branch" label="Branch">
              <span className="mc-pr-branch">{pr.branch} → main</span>
              <Tool
                label={copy}
                icon={copy === "Branch copied" ? "check" : "copy"}
                onClick={async () => setCopy((await copyFeedText(pr.branch)) ? "Branch copied" : "Copy unavailable")}
                onPointerLeave={() => setCopy("Copy branch")}
              />
            </MetaRow>
            <MetaRow icon="file-diff" label="Changes">
              <Counts added={pr.added} removed={pr.removed} />
            </MetaRow>
            <MetaRow icon="layers" label="Labels">
              {labels.length ? (
                labels.map((name) => (
                  <span key={name} className="mc-pr-label">
                    {name}
                  </span>
                ))
              ) : (
                <span className="mc-pr-muted">None</span>
              )}
              <MenuTool icon="edit" label="Edit labels" menuLabel="Labels" align="start">
                {() => (
                  <PickMenu
                    title="Labels"
                    options={allLabels}
                    chosen={labels}
                    onToggle={(name) => setLabels(toggled(labels, name))}
                  />
                )}
              </MenuTool>
            </MetaRow>
            <MetaRow icon="users" label="Reviewers">
              {reviewers.length ? reviewers.join(", ") : <span className="mc-pr-muted">None</span>}
              <MenuTool icon="edit" label="Request reviewers" menuLabel="Request reviewers" align="start">
                {() => (
                  <PickMenu
                    title="Request reviewers"
                    options={allReviewers.map((name) => ({ name }))}
                    chosen={reviewers}
                    onToggle={(name) => setReviewers(toggled(reviewers, name))}
                  />
                )}
              </MenuTool>
            </MetaRow>
            {mergeStatus.length > 0 && (
              <MetaRow icon="merge" label="Merge">
                {mergeStatus.map((item, index) => (
                  <span key={item.text} className="mc-pr-merge-status" data-tone={item.tone}>
                    {index > 0 && "· "}
                    {item.text}
                  </span>
                ))}
              </MetaRow>
            )}
          </dl>
        )}
        <nav className="detail-tabs" aria-label="Pull request sections">
          {SECTIONS.map((tab) => (
            <button key={tab.id} type="button" aria-pressed={tab.id === active} onClick={() => onSection(tab.id)}>
              {tab.label}
              {tab.id === "checks" && failing > 0 && (
                <span className="detail-tab-count" data-tone="error">
                  {failing} failed
                </span>
              )}
              {tab.id === "timeline" && unresolved > 0 && (
                <span className="detail-tab-count" data-tone="warning">
                  {unresolved} open
                </span>
              )}
            </button>
          ))}
        </nav>
        {active === "description" && (
          <div className="mc-pr-description">
            {bodyDraft === null ? (
              <>
                <MarkdownBody content={body} emptyText="No description provided." />
                <Reactions />
              </>
            ) : (
              <div className="mc-pr-edit-body">
                <textarea
                  rows={12}
                  className="mc-pr-field mc-pr-field-mono"
                  aria-label="Pull request description"
                  value={bodyDraft}
                  autoFocus
                  onChange={(event) => setBodyDraft(event.target.value)}
                />
                <div className="mc-pr-edit-actions">
                  <button type="button" className="mc-pr-pill" data-size="small" onClick={() => setBodyDraft(null)}>
                    Cancel
                  </button>
                  <button
                    type="button"
                    className="mc-pr-pill"
                    data-size="small"
                    data-variant="primary"
                    onClick={() => {
                      setBody(bodyDraft);
                      setBodyDraft(null);
                    }}
                  >
                    Save
                  </button>
                </div>
              </div>
            )}
          </div>
        )}
        {active === "checks" && <Checks checks={pr.checks ?? []} />}
        {active === "timeline" && <Timeline pr={pr} onJump={(path) => onSection("code", path)} />}
        {active === "code" && <Code pr={pr} file={file} onFile={(path) => onSection("code", path)} />}
      </section>
    </div>
  );
}
