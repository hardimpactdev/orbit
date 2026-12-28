// Mission Control's task page as it ships. Its pieces that the Tasks panel's mock already has
// (breadcrumbs, key-value rows, brief, objectives) are the same components.
import { useId, useState, type ReactNode } from "react";
import { Icon } from "./Icon";
import { MissionControlBreadcrumb } from "./MissionControlBreadcrumb";
import { PropertyIcon } from "./MissionControlProperties";
import {
  recordedAt,
  STAGES,
  taskRecord,
  type AgentRecord,
  type RecordedUsage,
  type Revision,
  type StageState,
  type TaskRecord,
  type TaskTone,
} from "./missionControlTasks";
import { formatAge } from "./pullRequestFixture";
import {
  Brief,
  DatabaseId,
  DiffStat,
  Glyph,
  ObjectivesList,
  prIcons,
  Unavailable,
} from "./TaskDetailPanel";
import { instanceStateText, taskInstance, useInstanceState } from "./TaskInstance";
import { checkedCount, formatCount, taskChanges, taskKey, taskPullRequest, type BoardTask } from "./tasksFixture";
import "./DetailTabs.css";
import "./TaskDetailPanel.css";
import "./MissionControlTask.css";

const TABS = ["brief", "objectives", "agents", "evidence"] as const;
type Tab = (typeof TABS)[number];
const tabLabels: Record<Tab, string> = {
  brief: "Brief",
  objectives: "Objectives",
  agents: "Agents",
  evidence: "Evidence",
};

const toneIcons: Record<TaskTone, string> = {
  working: "circle-dashed-dot",
  waiting: "clock",
  question: "help",
  attention: "error-circle",
  open: "merge",
  done: "check",
  idle: "circle",
};
/** The state's glyph in its colour; Working turns. */
const Tone = ({ tone }: { tone: TaskTone }) => (
  <span className="mc-tone" data-tone={tone}>
    <Icon name={toneIcons[tone]} />
  </span>
);

const stageStates: Record<StageState, { label: string; icon: string }> = {
  passed: { label: "Passed", icon: "check" },
  failed: { label: "Failed", icon: "error-circle" },
  active: { label: "Active", icon: "circle-dashed-dot" },
  pending: { label: "Pending", icon: "circle-dashed" },
  blocked: { label: "Blocked", icon: "help" },
  superseded: { label: "Superseded", icon: "circle-dashed" },
  "not-applicable": { label: "Not applicable", icon: "circle-dashed" },
};
/** The PR stage draws its pull request instead, as the Pull request row does. */
const stagePullRequests: Partial<Record<StageState, keyof typeof prIcons>> = {
  active: "open",
  passed: "merged",
  failed: "closed",
};
const stageLabel = (stage: string, state: StageState) =>
  stage === "PR" && state === "active" ? "Open" : stageStates[state].label;

const short = (commit: string) => commit.slice(0, 12);

function usageText({ input, output, cost }: RecordedUsage) {
  return `${formatCount(input)} in · ${formatCount(output)} out · $${cost.toFixed(2)} (estimated)`;
}

/** The buttons Orbit offers now. Cancelling asks first, and Request changes asks what should change. */
function Actions({ actions }: { actions: readonly string[] }) {
  const [asking, setAsking] = useState<string | null>(null);
  const field = useId();
  const prompts: Record<string, string> = {
    "Cancel task": "Cancel this task? Its work stops and cannot be resumed.",
    "Archive task":
      "Archive this task? All of its conversations and tool activity are permanently deleted and cannot be restored. Its retained results, findings and usage remain.",
    "Request changes": "What should change?",
  };
  return (
    <div className="mc-task-actions">
      <div role="toolbar" aria-label="Task actions">
        {actions.map((action) => (
          <button
            key={action}
            type="button"
            className="td-button"
            onClick={() => setAsking(action !== asking && prompts[action] ? action : null)}
          >
            {action}
          </button>
        ))}
      </div>
      {asking && (
        <div className="mc-task-prompt" role="dialog" aria-label={asking}>
          {asking === "Request changes" ? (
            <>
              <label htmlFor={field}>{prompts[asking]}</label>
              <textarea id={field} rows={3} />
            </>
          ) : (
            <p>{prompts[asking]}</p>
          )}
          <div>
            <button
              type="button"
              className="td-button"
              data-destructive={asking !== "Request changes" || undefined}
              onClick={() => setAsking(null)}
            >
              {asking}
            </button>
            <button type="button" className="td-button" onClick={() => setAsking(null)}>
              {asking === "Archive task" ? "Cancel" : "Not now"}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

function MetaRow({ icon, label, children }: { icon: string; label: string; children: ReactNode }) {
  return (
    <div className="td-meta-row">
      <dt>
        <PropertyIcon name={icon} original={{ size: 14 }} />
        <span className="td-meta-label">{label}</span>
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

function KeyValues({
  task,
  record,
  onOpenPr,
}: {
  task: BoardTask;
  record: TaskRecord;
  onOpenPr: (id: string) => void;
}) {
  const switched = useInstanceState(task.waitingOn === "checks");
  const pr = taskPullRequest(task);
  const changes = taskChanges(task);
  const running = task.lane === "In progress" && task.workspace;
  const instance =
    record.instance ?? (running ? { label: instanceStateText[taskInstance(task, switched)], alarming: false } : undefined);
  return (
    <dl className="td-meta">
      <MetaRow icon="circle" label="Status">
        <Tone tone={record.status.tone} />
        <span className="td-truncate">{record.status.label}</span>
      </MetaRow>
      {record.attention && (
        <MetaRow icon="help" label="Attention">
          <Tone tone={record.attention.tone} />
          <span className="mc-fixed">{record.attention.title}</span>
          <span className="td-truncate td-quiet">
            {record.attention.who} · {record.attention.reason}
          </span>
        </MetaRow>
      )}
      <MetaRow icon="server" label="Instance">
        {task.workspace ? (
          <>
            <span className="td-truncate">{task.workspace}</span>
            <span className="mc-fixed">
              {task.node && `on ${task.node}`}
              {instance && " · "}
              {instance && <span className={instance.alarming ? "mc-alarm" : undefined}>{instance.label}</span>}
            </span>
          </>
        ) : (
          <span className="td-quiet">No instance yet</span>
        )}
      </MetaRow>
      {record.blockedBy && (
        <MetaRow icon="lock" label="Blocked by">
          <span className="mc-wrap">{record.blockedBy}</span>
        </MetaRow>
      )}
      {task.branch && (
        <MetaRow icon="branch" label="Branch">
          <span className="td-truncate td-quiet">{task.branch}</span>
        </MetaRow>
      )}
      {pr && (
        <MetaRow icon="pull-request" label="Pull request">
          <button
            type="button"
            className="td-pr-link"
            aria-label={`Open linked pull request ${pr.id}`}
            onClick={() => onOpenPr(pr.id)}
          >
            <Glyph name={prIcons[pr.state].name} tone={pr.state === "open" ? "success" : pr.state} />
            <span>{prIcons[pr.state].label}</span>
            <span className="td-quiet">#{pr.number}</span>
          </button>
        </MetaRow>
      )}
      <MetaRow icon="usage" label="Usage">
        {task.tokens ? (
          <span className="td-truncate" data-tip={`${task.tokens.toLocaleString("en-US")} tokens`}>
            {formatCount(task.tokens)} tokens
          </span>
        ) : (
          <span>–</span>
        )}
      </MetaRow>
      {task.changesCode !== false && (
        <MetaRow icon="file-diff" label="Changes">
          {changes ? (
            <DiffStat added={changes.added} removed={changes.removed} />
          ) : (
            <span className="td-quiet">Not reported yet</span>
          )}
        </MetaRow>
      )}
      {record.usage && (
        <MetaRow icon="usage" label="Recorded usage">
          <span className="td-truncate">{usageText(record.usage)}</span>
        </MetaRow>
      )}
      {record.reviewed && (
        <MetaRow icon="check" label="Reviewed commit">
          <span className="td-truncate td-quiet mc-mono" data-tip={record.reviewed}>
            {short(record.reviewed)}
          </span>
        </MetaRow>
      )}
    </dl>
  );
}

function StageIcon({ stage, state }: { stage: string; state: StageState }) {
  if (stage !== "PR") return <Icon name={stageStates[state].icon} />;
  const pr = stagePullRequests[state];
  if (!pr) return <Glyph name="pull-request" size={12} tone="muted" />;
  return <Glyph name={prIcons[pr].name} size={12} tone={pr === "open" ? "success" : pr} />;
}

function Stages({ revision }: { revision: Revision }) {
  return (
    <ol>
      {STAGES.map((stage, index) => {
        const state = revision.stages[index]!;
        const label = stageLabel(stage, state);
        return (
          <li key={stage} data-state={state} aria-label={`${stage}: ${label}`} data-tip={`${stage}: ${label}`}>
            <StageIcon stage={stage} state={state} />
            <span className="mc-stage-name">{stage}</span>
            <span className="mc-stage-state">{label}</span>
          </li>
        );
      })}
    </ol>
  );
}

/** The current revision is open. An older one shows its results in words until it is opened. */
function RevisionCard({ revision }: { revision: Revision }) {
  const header = (
    <header>
      <span>Revision {revision.number}</span>
      <code data-tip={revision.commit}>{short(revision.commit)}</code>
      <span className="mc-revision-pill" data-current={revision.current || undefined}>
        {revision.current ? "Current" : "Superseded"}
      </span>
      <time>{formatAge(revision.minutesAgo)}</time>
    </header>
  );
  if (revision.current)
    return (
      <article className="mc-revision" aria-label={`Revision ${revision.number}`}>
        {header}
        <Stages revision={revision} />
      </article>
    );
  const results = STAGES.flatMap((stage, index) => {
    const state = revision.stages[index]!;
    return state === "passed" || state === "failed" || state === "blocked"
      ? [`${stage} ${stageLabel(stage, state).toLowerCase()}`]
      : [];
  });
  return (
    <details className="mc-revision" aria-label={`Revision ${revision.number}`}>
      <summary>
        {header}
        <p>{results.join(" · ")}</p>
      </summary>
      <Stages revision={revision} />
    </details>
  );
}

const agentTones: Record<AgentRecord["state"], TaskTone> = {
  Working: "working",
  Idle: "idle",
  Done: "done",
  Failed: "attention",
};

function Agents({ task, agents }: { task: BoardTask; agents: readonly AgentRecord[] }) {
  if (!agents.length) return <p className="td-empty">No agent has started.</p>;
  return (
    <ul className="mc-agents">
      {agents.map((agent) => {
        const asks = agent.attention !== undefined && agent.state !== "Failed";
        const tone = asks ? "question" : agentTones[agent.state];
        const facts = [agent.usage && usageText(agent.usage), agent.history && `History ${agent.history.toLowerCase()}`];
        return (
          <li key={agent.role}>
            <span className="mc-agent-mark" data-provider={agent.provider}>
              <Icon name={agent.provider === "claudeAgent" ? "claude" : "openai"} />
              {/* Done and idle draw no badge, as in the thread list. */}
              {tone !== "done" && tone !== "idle" && <Tone tone={tone} />}
            </span>
            <span className="mc-agent-copy">
              <strong>{task.title}</strong>
              <small>
                {agent.role} · whole task · {agent.model}
              </small>
              <small>{facts.filter(Boolean).join(" · ")}</small>
              {agent.attention && (
                <small className="mc-agent-attention" data-tone={tone}>
                  {agent.attention}
                </small>
              )}
            </span>
            <span className="mc-agent-state" data-tone={tone}>
              {asks ? (
                <>
                  <Tone tone="question" /> Needs answer
                </>
              ) : agent.state === "Working" ? (
                <span role="img" aria-label="Working">
                  <Tone tone="working" />
                </span>
              ) : (
                agent.state
              )}
            </span>
          </li>
        );
      })}
    </ul>
  );
}

function EvidenceSection({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section aria-label={title}>
      <h3>{title}</h3>
      {children}
    </section>
  );
}

function Evidence({ record }: { record: TaskRecord }) {
  const kept = record.agents.filter((agent) => agent.history);
  const open = record.findings.filter((finding) => finding.state === "Open");
  const earlier = record.findings.filter((finding) => finding.state !== "Open");
  const findings = (list: TaskRecord["findings"]) => (
    <ul>
      {list.map((finding) => (
        <li key={finding.description} className="mc-finding" data-open={finding.state === "Open" || undefined}>
          <strong>
            {finding.category} · {finding.state}
          </strong>
          <span>{finding.description}</span>
          <small>
            {short(finding.commit)} · {recordedAt(finding.minutesAgo)}
          </small>
        </li>
      ))}
    </ul>
  );
  return (
    <div className="mc-evidence">
      <EvidenceSection title="Checks">
        {record.checks.length ? (
          <ul>
            {record.checks.map((check) => (
              <li key={check.commit}>
                <span className="mc-evidence-lead">
                  <strong data-failed={check.status === "Failed" || undefined}>{check.status}</strong>
                  <small>
                    {["Project check", short(check.commit), check.exit !== null && `exit ${check.exit}`, recordedAt(check.minutesAgo)]
                      .filter(Boolean)
                      .join(" · ")}
                  </small>
                </span>
                <small>{check.summary}</small>
              </li>
            ))}
          </ul>
        ) : (
          <p>The Hub ran no check.</p>
        )}
      </EvidenceSection>
      {record.deliveries.length > 0 && (
        <EvidenceSection title="Deliveries">
          <ul>
            {record.deliveries.map((delivery) => (
              <li key={delivery.commit}>
                <small>
                  Delivered {short(delivery.commit)} · {recordedAt(delivery.minutesAgo)}
                </small>
                <span>{delivery.summary}</span>
                <small>Reported by the agent: {delivery.reported.join(", ")}</small>
              </li>
            ))}
          </ul>
        </EvidenceSection>
      )}
      <EvidenceSection title="Reviews">
        {record.reviews.length ? (
          <ul>
            {record.reviews.map((review) => (
              <li key={review.commit}>
                <span className="mc-evidence-lead">
                  <strong>{review.verdict}</strong>
                  <small>
                    {short(review.commit)} · {recordedAt(review.minutesAgo)}
                  </small>
                </span>
                {review.title && <span>{review.title}</span>}
              </li>
            ))}
          </ul>
        ) : (
          <p>No review was recorded.</p>
        )}
      </EvidenceSection>
      <EvidenceSection title="Findings">
        {!record.findings.length ? (
          <p>No reviewer raised a blocking finding.</p>
        ) : (
          <>
            {open.length ? findings(open) : <p>No finding is open.</p>}
            {earlier.length > 0 && (
              <>
                <h4>Earlier findings</h4>
                {findings(earlier)}
              </>
            )}
          </>
        )}
      </EvidenceSection>
      <EvidenceSection title="Conversation history">
        <p>
          {kept.length ? `${kept.length} kept conversation${kept.length === 1 ? "" : "s"}.` : "No conversation was kept."}
        </p>
        {kept.length > 0 && (
          <ul>
            {kept.map((agent, index) => (
              <li key={agent.role}>
                <span className="mc-evidence-lead">
                  <strong>{agent.history}</strong>
                  <small>
                    {agent.role} · agent {index + 1}
                  </small>
                </span>
              </li>
            ))}
          </ul>
        )}
      </EvidenceSection>
    </div>
  );
}

export function MissionControlTask({
  id,
  section,
  onSection,
  onBack,
  onOpenPr,
}: {
  id: number;
  section: string;
  onSection: (section: string) => void;
  onBack: () => void;
  onOpenPr: (id: string) => void;
}) {
  const found = taskRecord(id);
  if (!found)
    return (
      <Unavailable
        id={id}
        onBack={onBack}
        nav={<MissionControlBreadcrumb list="Tasks" current={`#${id}`} onBack={onBack} />}
      />
    );
  const { task, record } = found;
  const active = TABS.find((tab) => tab === section) ?? "brief";
  const counts: Record<Tab, string | undefined> = {
    brief: undefined,
    objectives: `${checkedCount(task)}/${task.objectives.length}`,
    agents: String(record.agents.length),
    evidence: String(record.checks.length + record.reviews.length),
  };
  return (
    <section className="td mc-task" aria-label={`Task ${taskKey(task)}`}>
      <MissionControlBreadcrumb
        list="Tasks"
        current={taskKey(task)}
        beside={<DatabaseId id={task.id} />}
        onBack={onBack}
      >
        <span className="mc-live" role="status">
          Live
        </span>
      </MissionControlBreadcrumb>
      <div className="mc-task-head">
        <h2 className="td-title">{task.title}</h2>
        {record.problem && (
          <p className="td-error">
            <span className="td-error-cause">
              {record.problem.cause}
              {record.problem.detail && "."}
            </span>
            {record.problem.detail && ` ${record.problem.detail}`}
          </p>
        )}
        {record.actions.length > 0 && <Actions key={id} actions={record.actions} />}
      </div>
      <div className="td-scroll">
        <KeyValues task={task} record={record} onOpenPr={onOpenPr} />
        {record.revisions.length > 0 && (
          <section className="mc-delivery" aria-labelledby="mc-delivery">
            <h3 id="mc-delivery">Delivery</h3>
            {[...record.revisions].reverse().map((revision) => (
              <RevisionCard key={revision.number} revision={revision} />
            ))}
          </section>
        )}
        <div className="detail-tabs" role="tablist" aria-label="Task detail sections">
          {TABS.map((tab) => (
            <button
              key={tab}
              type="button"
              role="tab"
              id={`mc-tab-${tab}`}
              aria-selected={tab === active}
              aria-controls="mc-tabpanel"
              onClick={() => onSection(tab)}
            >
              {tabLabels[tab]}
              {counts[tab] && <span className="detail-tab-count">{counts[tab]}</span>}
            </button>
          ))}
        </div>
        <div className="td-tabpanel" id="mc-tabpanel" role="tabpanel" aria-labelledby={`mc-tab-${active}`}>
          {active === "brief" && (
            <>
              {record.attention && (
                <div className="mc-attention" data-tone={record.attention.tone}>
                  <Tone tone={record.attention.tone} />
                  <span>
                    <strong>{record.attention.title}</strong>
                    <span className="td-quiet"> · {record.attention.who}</span>
                    <br />
                    {record.attention.reason}: {record.attention.message}
                  </span>
                  <time>{formatAge(record.attention.minutesAgo)}</time>
                </div>
              )}
              <Brief source={task.brief} />
            </>
          )}
          {active === "objectives" && <ObjectivesList objectives={task.objectives} />}
          {active === "agents" && <Agents task={task} agents={record.agents} />}
          {active === "evidence" && <Evidence record={record} />}
        </div>
      </div>
    </section>
  );
}
