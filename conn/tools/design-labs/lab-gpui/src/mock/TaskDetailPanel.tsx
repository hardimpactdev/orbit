import { Fragment, useState, type CSSProperties, type ReactNode } from "react";
import { requests } from "./desktopPullRequests";
import { AgentsList } from "../../../lab-ios/src/components/TaskDetailRows";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { Icon as IosIcon, StatusRing } from "../../../lab-ios/src/components/Icon";
import { Icon } from "./Icon";
import {
  checkedCount,
  findTask,
  formatDuration,
  formatCount,
  taskChanges,
  taskKey,
  taskPullRequest,
  type BoardTask,
  type TaskObjective,
} from "./tasksFixture";
import { instanceStateText, taskInstance, useInstanceState } from "./TaskInstance";
import "./DetailTabs.css";
import "./TaskDetailPanel.css";

/** Section strings the panel reads from `section` and reports through `onNavigate`. */
export const TASK_DETAIL_SECTIONS = ["brief", "objectives", "agents"] as const;
export type TaskDetailSection = (typeof TASK_DETAIL_SECTIONS)[number];

const sectionLabels: Record<TaskDetailSection, string> = {
  brief: "Brief",
  objectives: "Objectives",
  agents: "Agents",
};

function parseSection(section: string | undefined): TaskDetailSection {
  const value = section?.trim().toLowerCase();
  return TASK_DETAIL_SECTIONS.find((candidate) => candidate === value) ?? "brief";
}

const glyphPath = "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/";
const glyphs = import.meta.glob<string>(
  "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/{chevron-left,chevron-right,chevron-down,server,branch,pull-request,pull-request-closed,merge,usage,file-diff,check,circle,circle-dashed,close,question,agent,unplug,lock,help}.svg",
  { eager: true, import: "default", query: "?url" },
);

export function Glyph({ name, tone, size = 14 }: { name: string; tone?: Tone; size?: number }) {
  const src = glyphs[`${glyphPath}${name}.svg`];
  return (
    <span
      aria-hidden="true"
      className="td-glyph"
      data-name={name}
      data-tone={tone}
      style={{ "--glyph": `url("${src}")`, "--size": `${size}px` } as CSSProperties}
    />
  );
}

type Tone = "success" | "info" | "warning" | "destructive" | "muted" | "merged" | "closed";

interface ResolvedTask {
  task: BoardTask;
  key: string;
  pr?: { id: string; number: number; state: "open" | "merged" | "closed" } | undefined;
  added?: number | undefined;
  removed?: number | undefined;
}

function resolveTask(id: number): ResolvedTask | null {
  const task = findTask(id);
  if (!task) return null;
  const changes = taskChanges(task);
  return {
    task,
    key: taskKey(task),
    pr: taskPullRequest(task),
    added: changes?.added,
    removed: changes?.removed,
  };
}

const exact = (n: number) => n.toLocaleString("en-US");

/** Agent time and tokens; tokens in the compact form, exact in the tooltip. */
function Usage({ task }: { task: BoardTask }) {
  if (task.agent_minutes === undefined && task.tokens === undefined) return <>{DASH}</>;
  const tokens = task.tokens;
  return (
    <>
      {task.agent_minutes !== undefined && formatDuration(task.agent_minutes)}
      {task.agent_minutes !== undefined && tokens !== undefined && " · "}
      {tokens !== undefined && (
        <span data-tip={`${exact(tokens)} tokens`}>
          <span aria-hidden="true">{formatCount(tokens)} tokens</span>
          <span className="td-sr">{exact(tokens)} tokens</span>
        </span>
      )}
    </>
  );
}

const DASH = "–";

export const prIcons = {
  open: { name: "pull-request", label: "Open" },
  merged: { name: "merge", label: "Merged" },
  closed: { name: "pull-request-closed", label: "Closed" },
} as const;

/** Lines added and removed in the compact form; the tooltip and label give the exact numbers. */
export function DiffStat({ added, removed }: { added: number; removed: number }) {
  const label = `${exact(added)} lines added, ${exact(removed)} removed`;
  return (
    <span className="td-diff" data-tip={label}>
      <span data-kind="added" aria-hidden="true">
        +{formatCount(added)}
      </span>
      <span data-kind="removed" aria-hidden="true">
        −{formatCount(removed)}
      </span>
      <span className="td-sr">{label}</span>
    </span>
  );
}

function Inline({ text }: { text: string }) {
  const nodes: ReactNode[] = [];
  let offset = 0;
  for (const part of text.split(/(`[^`]+`|\*\*[^*]+\*\*)/g)) {
    if (part.startsWith("`") && part.endsWith("`") && part.length > 2)
      nodes.push(<code key={offset}>{part.slice(1, -1)}</code>);
    else if (part.startsWith("**") && part.endsWith("**") && part.length > 4)
      nodes.push(<strong key={offset}>{part.slice(2, -2)}</strong>);
    else nodes.push(<Fragment key={offset}>{part}</Fragment>);
    offset += part.length;
  }
  return <>{nodes}</>;
}

/** Headings, paragraphs and bullet lists: all a task brief uses. Headings stay at body size. */
export function Brief({ source }: { source: string }) {
  if (!source.trim()) return <p className="td-empty">No brief.</p>;
  const blocks: ReactNode[] = [];
  let list: { line: number; text: string }[] = [];
  const flush = () => {
    const [first] = list;
    if (!first) return;
    const items = list;
    list = [];
    blocks.push(
      <ul key={first.line}>
        {items.map((item) => (
          <li key={item.line}>
            <Inline text={item.text} />
          </li>
        ))}
      </ul>,
    );
  };
  for (const [lineNumber, raw] of source.split("\n").entries()) {
    const line = raw.trimEnd();
    const bullet = /^\s*[-*]\s+(.*)$/.exec(line);
    if (bullet) {
      list.push({ line: lineNumber, text: bullet[1]! });
      continue;
    }
    flush();
    if (!line.trim()) continue;
    const heading = /^#{1,6}\s+(.*)$/.exec(line);
    blocks.push(
      heading ? (
        <h3 key={lineNumber}>
          <Inline text={heading[1]!} />
        </h3>
      ) : (
        <p key={lineNumber}>
          <Inline text={line} />
        </p>
      ),
    );
  }
  flush();
  return <div className="td-brief">{blocks}</div>;
}

export function MetaRow({ icon, label, children }: { icon: string; label: string; children: ReactNode }) {
  return (
    <div className="td-meta-row">
      <dt>
        <Glyph name={icon} />
        <span className="td-meta-label">{label}</span>
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

interface PanelProps {
  id: number;
  onBack: () => void;
  onOpenPr: (id: string) => void;
  section?: string | undefined;
  onNavigate?: ((section: string) => void) | undefined;
}

export function Nav({
  task,
  onBack,
  children,
}: {
  task?: { id: number; key: string } | undefined;
  onBack: () => void;
  /** What stands at the right end of the bar. */
  children?: ReactNode;
}) {
  return (
    <nav className="td-nav" aria-label="Task breadcrumbs">
      <button type="button" className="td-back" onClick={onBack}>
        <Glyph name="chevron-left" size={16} />
        Tasks
      </button>
      {task && (
        <>
          <span className="td-sep" aria-hidden="true">
            /
          </span>
          <span className="td-key" aria-current="page">
            {task.key}
          </span>
          <DatabaseId id={task.id} />
        </>
      )}
      {children}
    </nav>
  );
}

/** The global database ID sits beside the project ID, quieter, and copies as a bare number. */
function DatabaseId({ id }: { id: number }) {
  const [copied, setCopied] = useState<"copied" | "unavailable" | null>(null);
  const tip =
    copied === "copied"
      ? "Database ID copied"
      : copied === "unavailable"
        ? "Copy unavailable"
        : "Copy database ID";
  return (
    <button
      type="button"
      className="td-db-id"
      data-tip={tip}
      aria-label={`${tip}: ${id}`}
      onClick={async () => setCopied((await copyFeedText(String(id))) ? "copied" : "unavailable")}
      onPointerLeave={() => setCopied(null)}
      onBlur={() => setCopied(null)}
    >
      #{id}
      <Icon name={copied === "copied" ? "check" : "copy"} />
    </button>
  );
}

export function Unavailable({ id, onBack }: Pick<PanelProps, "id" | "onBack">) {
  return (
    <section className="td" aria-label={`Task #${id}`} data-state="unavailable">
      <Nav onBack={onBack} />
      <div className="td-unavailable" role="status">
        <Glyph name="unplug" size={20} />
        <div>
          <strong>Task unavailable</strong>
          <p>Task #{id} is not available in this environment.</p>
        </div>
        <button type="button" className="td-button" onClick={onBack}>
          Back to tasks
        </button>
      </div>
    </section>
  );
}

/** Acceptance criteria in position order. They have no status, agent, branch or page of their own. */
export function ObjectivesList({ objectives }: { objectives: readonly TaskObjective[] }) {
  if (!objectives.length) return <p className="td-empty">No objectives yet.</p>;
  const ordered = [...objectives].sort((a, b) => a.position - b.position);
  return (
    <>
      <ol className="td-objectives">
        {ordered.map((objective) => (
          <li
            key={objective.id}
            className="ios-detail-row td-objective"
            data-checked={objective.checked || undefined}
          >
            <span className="td-objective-mark">
              {objective.checked ? <IosIcon name="check-circle" size={17} /> : <StatusRing />}
            </span>
            <span>
              <strong>
                <span className="td-sr">{objective.checked ? "Checked: " : "Not checked: "}</span>
                {objective.title}
              </strong>
              {(objective.area || objective.verify_note) && (
                <small>
                  {objective.area}
                  {objective.area && objective.verify_note && " · "}
                  {objective.verify_note}
                </small>
              )}
            </span>
          </li>
        ))}
      </ol>
      <p className="td-objectives-note">
        Checked means the implementer reported it done. The reviewer verifies each objective.
      </p>
    </>
  );
}

function TaskDetailBody({
  resolved,
  onBack,
  onOpenPr,
  section,
  onNavigate,
}: Omit<PanelProps, "id"> & { resolved: ResolvedTask }) {
  const [localSection, setLocalSection] = useState<TaskDetailSection>("brief");
  const active = section === undefined ? localSection : parseSection(section);
  const { task, key } = resolved;
  const switched = useInstanceState(task.waitingOn === "checks");
  // `hub.instance_state` while the task runs: ORB-287's comes from the State inspector.
  const instance = task.lane === "In progress" && task.workspace ? taskInstance(task, switched) : undefined;
  const select = (next: TaskDetailSection) => {
    setLocalSection(next);
    onNavigate?.(next);
  };
  const counts: Record<TaskDetailSection, string | undefined> = {
    brief: undefined,
    objectives: `${checkedCount(task)}/${task.objectives.length}`,
    agents: String(task.agents.length),
  };
  const pr = resolved.pr;
  const prIcon = pr ? prIcons[pr.state] : undefined;

  return (
    <section className="td" aria-label={`Task ${key}`} data-state="ready" data-section={active}>
      <Nav task={{ id: task.id, key }} onBack={onBack} />
      <div className="td-body">
        <h2 className="td-title">{task.title}</h2>
        {task.error && (
          <p className="td-error">
            <span className="td-error-cause">
              {task.error.cause}
              {task.error.detail && "."}
            </span>
            {task.error.detail && ` ${task.error.detail}`}
          </p>
        )}
        <div className="td-scroll">
          <dl className="td-meta">
            <MetaRow icon="circle" label="Status">
              {task.status}
            </MetaRow>
            <MetaRow icon="server" label="Instance">
              {task.workspace ? (
                <>
                  <span className="td-truncate">{task.workspace}</span>
                  {task.node && <span className="td-quiet">on {task.node}</span>}
                  {instance && <span className="td-quiet">· {instanceStateText[instance]}</span>}
                </>
              ) : (
                <span className="td-quiet">No instance yet</span>
              )}
            </MetaRow>
            {task.branch && (
              <MetaRow icon="branch" label="Branch">
                <span className="td-truncate td-quiet">{task.branch}</span>
              </MetaRow>
            )}
            {pr && prIcon && (
              <MetaRow icon="pull-request" label="Pull request">
                <button
                  type="button"
                  className="td-pr-link"
                  aria-label={`Open linked pull request ${pr.id}`}
                  onClick={() => onOpenPr(pr.id)}
                >
                  <Glyph name={prIcon.name} tone={pr.state === "open" ? "success" : pr.state} />
                  <span>{prIcon.label}</span>
                  <span className="td-quiet">#{pr.number}</span>
                </button>
              </MetaRow>
            )}
            <MetaRow icon="usage" label="Usage">
              <span className="td-truncate">
                <Usage task={task} />
              </span>
            </MetaRow>
            {task.changesCode !== false && (
              <MetaRow icon="file-diff" label="Changes">
                {resolved.added === undefined || resolved.removed === undefined ? (
                  <span className="td-quiet">Not reported yet</span>
                ) : (
                  <DiffStat added={resolved.added} removed={resolved.removed} />
                )}
              </MetaRow>
            )}
          </dl>
          <div className="detail-tabs" role="tablist" aria-label="Task detail sections">
            {TASK_DETAIL_SECTIONS.map((name) => (
              <button
                key={name}
                type="button"
                role="tab"
                id={`td-tab-${name}`}
                aria-selected={active === name}
                aria-controls="td-tabpanel"
                onClick={() => select(name)}
              >
                {sectionLabels[name]}
                {counts[name] && <span className="detail-tab-count">{counts[name]}</span>}
              </button>
            ))}
          </div>
          <div
            className="td-tabpanel"
            id="td-tabpanel"
            role="tabpanel"
            aria-labelledby={`td-tab-${active}`}
          >
            {active === "brief" && <Brief source={task.brief} />}
            {active === "objectives" && <ObjectivesList objectives={task.objectives} />}
            {active === "agents" && <AgentsList agents={task.agents} />}
          </div>
        </div>
      </div>
    </section>
  );
}

export function TaskDetailPanel({ id, onBack, onOpenPr, section, onNavigate }: PanelProps) {
  const resolved = resolveTask(id);
  if (!resolved) return <Unavailable id={id} onBack={onBack} />;
  return (
    <TaskDetailBody
      key={id}
      resolved={resolved}
      onBack={onBack}
      onOpenPr={onOpenPr}
      section={section}
      onNavigate={onNavigate}
    />
  );
}
