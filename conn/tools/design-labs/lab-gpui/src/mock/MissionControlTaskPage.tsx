// Mission Control's redesigned task page. The shipped one is `MissionControlTask.tsx`.
import { MissionControlBreadcrumb } from "./MissionControlBreadcrumb";
import { Delivery, type StageName } from "./MissionControlDelivery";
import { Menu, type MenuEntry } from "./MissionControlMenu";
import { DetailNotice, DetailPage, DetailTabs, usePrompt, type Prompt } from "./MissionControlPage";
import { LineDiff, Property, PropertyLink, PropertyList } from "./MissionControlProperties";
import { isRunning, plainStatus } from "./missionControlStatus";
import { Evidence } from "./MissionControlTask";
import { taskRecord, type AgentRecord, type TaskRecord } from "./missionControlTasks";
import { StateIcon } from "./StateIcon";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { Icon } from "./Icon";
import { findPullRequest, formatAge } from "./pullRequestFixture";
import { Brief } from "./TaskDetailPanel";
import { instanceStateText, taskInstance, useInstanceState } from "./TaskInstance";
import {
  BOARD_NOW,
  checkedCount,
  findTask,
  formatCount,
  taskChanges,
  taskKey,
  taskPullRequest,
  type BoardTask,
  type TaskObjective,
} from "./tasksFixture";
import "./TaskDetailPanel.css";
import "./MissionControlTaskPage.css";

const TABS = ["brief", "objectives", "agents", "evidence"] as const;

/** What an action asks before it is sent, and what the page says after. */
const prompts: Readonly<Record<string, Prompt>> = {
  "Request changes": {
    text: "What should change?",
    field: true,
    confirm: "Request changes",
    done: "Changes requested. The implementer continues with your words.",
  },
  "Archive task": {
    text: "Archive this task? Its conversations and tool activity are deleted for good. Its results, findings and usage stay.",
    confirm: "Archive task",
    danger: true,
    done: "Task archived.",
  },
  "Cancel task": {
    text: "Cancel this task? Its work stops and cannot be resumed.",
    confirm: "Cancel task",
    danger: true,
    done: "Task cancelled.",
  },
};
const sent: Readonly<Record<string, string>> = {
  Start: "Start sent. The task begins when an instance is free.",
  Retry: "Retry sent. The task starts again from its last commit.",
  "Move to To do": "Moved to To do.",
};

function TaskMenu({
  task,
  record,
  prompt,
}: {
  task: BoardTask;
  record: TaskRecord;
  prompt: ReturnType<typeof usePrompt>;
}) {
  const act = (action: string) => {
    const question = prompts[action];
    if (question) prompt.ask(question);
    else prompt.tell(sent[action] ?? action);
  };
  const copy = (text: string, what: string) => async () =>
    prompt.tell((await copyFeedText(text)) ? `${what} copied.` : "The browser did not allow copying.");
  // A running task cannot be started; Cancel stands apart from what moves the task on.
  const offered = record.actions.filter(
    (action) => action !== "Cancel task" && !(action === "Start" && isRunning(task)),
  );
  const entries: MenuEntry[] = [
    ...offered.map((action) => ({ label: prompts[action]?.field ? `${action}…` : action, run: () => act(action) })),
    ...(offered.length ? (["separator"] as const) : []),
    { label: "Copy task ID", hint: taskKey(task), run: copy(taskKey(task), "Task ID") },
    ...(task.branch ? [{ label: "Copy branch name", run: copy(task.branch, "Branch name") }] : []),
    ...(record.actions.includes("Cancel task")
      ? (["separator", { label: "Cancel task", danger: true, run: () => act("Cancel task") }] as const)
      : []),
  ];
  return <Menu label="Task actions" entries={entries} />;
}

function Properties({
  task,
  record,
  onTask,
  onPr,
  onAgents,
}: {
  task: BoardTask;
  record: TaskRecord;
  onTask: (id: number) => void;
  onPr: (id: string) => void;
  onAgents: () => void;
}) {
  const switched = useInstanceState(task.waitingOn === "checks");
  const status = plainStatus(task, record, BOARD_NOW);
  const pr = taskPullRequest(task);
  const changes = taskChanges(task);
  const waitsFor = record.waitsFor === undefined ? undefined : findTask(record.waitsFor);
  const live = task.lane === "In progress" && task.workspace;
  const instance =
    record.instance ?? (live ? { label: instanceStateText[taskInstance(task, switched)], alarming: false } : undefined);
  const usage = record.usage;
  return (
    <PropertyList>
      <Property icon="circle" label="Status">
        {status.state && <StateIcon state={status.state} />}
        <span className="mc-cut">{status.text}</span>
      </Property>
      {record.attention && (
        <Property icon="help" label="Attention">
          <PropertyLink onClick={onAgents} tip="Show the agent that asks">
            <span className="mc-cut">{record.attention.who.split(" · ")[0]}</span>
            <span className="mc-quiet">· asked {formatAge(record.attention.minutesAgo)}</span>
          </PropertyLink>
        </Property>
      )}
      {waitsFor && (
        <Property icon="lock" label="Blocked by">
          <PropertyLink onClick={() => onTask(waitsFor.id)}>
            <span>{taskKey(waitsFor)}</span>
            <span className="mc-cut mc-quiet">{waitsFor.title}</span>
          </PropertyLink>
        </Property>
      )}
      {/* A finished task's instance is gone; a failed one's stays, to look at. */}
      {task.node && (task.lane !== "Done" || task.failed_at) && (
        <Property icon="server" label="Instance">
          <span className="mc-cut" data-tip={task.workspace}>
            {task.node}
            {instance && " · "}
            {instance && <span className={instance.alarming ? "mc-alarm" : undefined}>{instance.label}</span>}
          </span>
        </Property>
      )}
      {pr && (
        <Property icon="pull-request" label="Pull request">
          <PropertyLink onClick={() => onPr(pr.id)}>
            <StateIcon state={pr.state} />
            <span>#{pr.number}</span>
            <span className="mc-quiet">{{ open: "Open", merged: "Merged", closed: "Closed" }[pr.state]}</span>
          </PropertyLink>
        </Property>
      )}
      {changes && (
        <Property icon="file-diff" label="Changes">
          <LineDiff added={changes.added} removed={changes.removed} />
        </Property>
      )}
      {task.tokens !== undefined && (
        <Property icon="usage" label="Usage">
          <span
            className="mc-cut"
            data-tip={
              usage &&
              `${formatCount(usage.input)} tokens in, ${formatCount(usage.output)} out, over every turn. The cost is an estimate.`
            }
          >
            {formatCount(task.tokens)} tokens{usage && ` · $${usage.cost.toFixed(2)}`}
          </span>
        </Property>
      )}
    </PropertyList>
  );
}

function Objectives({ objectives }: { objectives: readonly TaskObjective[] }) {
  return (
    <>
      <ol className="mc-objectives">
        {[...objectives]
          .sort((a, b) => a.position - b.position)
          .map((objective) => (
            <li key={objective.id}>
              <StateIcon
                state={objective.checked ? "passed" : "waiting"}
                label={objective.checked ? "Checked" : "Not checked"}
              />
              <span>
                {objective.title}
                {(objective.area || objective.verify_note) && (
                  <small>{[objective.area, objective.verify_note].filter(Boolean).join(" · ")}</small>
                )}
              </span>
            </li>
          ))}
      </ol>
      <p className="mc-objectives-note">
        Checked means the implementer reported it done. The reviewer verifies each objective.
      </p>
    </>
  );
}

/** What an agent asks, or why it failed, stands under the page's title; the row says who it was. */
function Agents({ agents }: { agents: readonly AgentRecord[] }) {
  if (!agents.length) return <p className="td-empty">No agent has started.</p>;
  return (
    <ul className="mc-agent-list">
      {agents.map((agent) => {
        const asks = agent.attention !== undefined && agent.state !== "Failed";
        return (
          <li key={agent.role}>
            <span className="mc-agent-provider" data-provider={agent.provider}>
              <Icon name={agent.provider === "claudeAgent" ? "claude" : "openai"} />
            </span>
            <span className="mc-agent-what">
              <strong>{agent.role}</strong>
              <small>
                {agent.model}
                {agent.usage &&
                  ` · ${formatCount(agent.usage.input)} in, ${formatCount(agent.usage.output)} out · $${agent.usage.cost.toFixed(2)}`}
              </small>
            </span>
            <span className="mc-agent-now" data-tone={asks ? "warning" : agent.state === "Failed" ? "bad" : undefined}>
              {agent.state === "Working" && <StateIcon state="running" />}
              {asks ? "Needs an answer" : agent.state}
            </span>
          </li>
        );
      })}
    </ul>
  );
}

/** What the breadcrumbs call the task. */
export function taskCrumb(id: number) {
  const task = findTask(id);
  return task ? taskKey(task) : "Unknown task";
}

export function MissionControlTaskPage({
  id,
  section,
  onSection,
  onBack,
  onTask,
  onPr,
}: {
  id: number;
  section: string;
  onSection: (section: string) => void;
  onBack: () => void;
  onTask: (id: number) => void;
  onPr: (id: string, section?: string) => void;
}) {
  const prompt = usePrompt();
  const found = taskRecord(id);
  if (!found)
    return (
      <article className="mc-detail">
        <MissionControlBreadcrumb list="Tasks" current={taskCrumb(id)} onBack={onBack} />
        <p className="mc-detail-missing">This task is not in the lab’s fixtures.</p>
      </article>
    );
  const { task, record } = found;
  const active = TABS.find((tab) => tab === section) ?? "brief";
  const pr = taskPullRequest(task);
  const leads: Partial<Record<StageName, () => void>> = {
    Review: () => onSection("evidence"),
    ...(pr && { Checks: () => onPr(pr.id, "checks"), PR: () => onPr(pr.id) }),
  };
  const evidence = record.checks.length + record.reviews.length;
  return (
    <DetailPage
      list="Tasks"
      current={taskCrumb(id)}
      onBack={onBack}
      title={<h2>{task.title}</h2>}
      actions={<TaskMenu task={task} record={record} prompt={prompt} />}
      notices={
        <>
          {record.problem && (
            <DetailNotice tone="error" lead={record.problem.cause + (record.problem.detail ? "." : "")}>
              {record.problem.detail}
            </DetailNotice>
          )}
          {record.attention && (
            <DetailNotice tone="question" lead="Question.">
              {record.attention.message}
            </DetailNotice>
          )}
          {prompt.view}
        </>
      }
      properties={
        <>
          <Properties task={task} record={record} onTask={onTask} onPr={onPr} onAgents={() => onSection("agents")} />
          <Delivery record={record} pr={pr && findPullRequest(pr.id)} onStage={(stage) => leads[stage]} />
        </>
      }
      tabs={
        <DetailTabs
          label="Task"
          active={active}
          onSelect={onSection}
          tabs={[
            { id: "brief", label: "Brief" },
            { id: "objectives", label: "Objectives", count: `${checkedCount(task)}/${task.objectives.length}` },
            { id: "agents", label: "Agents", count: record.agents.length ? String(record.agents.length) : undefined },
            { id: "evidence", label: "Evidence", count: evidence ? String(evidence) : undefined },
          ]}
        />
      }
    >
      <div className="td td-tabpanel mc-detail-plain">
        {active === "brief" && <Brief source={task.brief} />}
        {active === "objectives" && <Objectives objectives={task.objectives} />}
        {active === "agents" && <Agents agents={record.agents} />}
        {active === "evidence" &&
          (evidence || record.deliveries.length ? (
            <Evidence record={record} time={formatAge} />
          ) : (
            <p className="td-empty">Nothing is recorded yet.</p>
          ))}
      </div>
    </DetailPage>
  );
}
