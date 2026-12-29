// Mission Control's redesigned task page. The shipped one is `MissionControlTask.tsx`.
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { Icon } from "./Icon";
import { Menu, type MenuEntry } from "./Menu";
import { Delivery, type StageName } from "./MissionControlDelivery";
import { evidenceCount, EvidenceList } from "./MissionControlEvidence";
import { DetailNotice, DetailPage, MissingPage, usePrompt, type Prompt } from "./MissionControlPage";
import { LineDiff, More, Property, PropertyLink, PropertyList } from "./MissionControlProperties";
import { Prose } from "./MissionControlProse";
import { Nothing, Row, Rows } from "./MissionControlRows";
import { isRunning, plainStatus } from "./missionControlStatus";
import { DetailTabs } from "./MissionControlTabs";
import { taskRecord, type AgentRecord, type TaskRecord } from "./missionControlTasks";
import { PanelBarButton, PanelBarGroup } from "./PanelBar";
import { findPullRequest, formatAge, ordinal } from "./pullRequestFixture";
import { StateIcon, type StateName } from "./StateIcon";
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
    destructive: true,
    done: "Task archived.",
  },
  "Cancel task": {
    text: "Cancel this task? Its work stops and cannot be resumed.",
    confirm: "Cancel task",
    destructive: true,
    done: "Task cancelled.",
  },
};
const answer: Prompt = {
  text: "Your answer",
  field: true,
  confirm: "Answer",
  done: "Answer sent. The implementer continues.",
};
const sent: Readonly<Record<string, string>> = {
  Start: "Start sent. The task begins when an instance is free.",
  Retry: "Retry sent. The task starts again from its last commit.",
  "Move to To do": "Moved to To do.",
};

/** The one thing the task needs from a person now, if anything: nothing while it simply runs. */
function mainAction(task: BoardTask, record: TaskRecord): { label: string; hold?: string | undefined } | undefined {
  if (task.attention) return { label: "Answer" };
  if (record.actions.includes("Retry")) return { label: "Retry" };
  if (!record.actions.includes("Start") || isRunning(task)) return undefined;
  const first = record.waitsFor === undefined ? undefined : findTask(record.waitsFor);
  return { label: "Start", hold: first && `Waits for ${taskKey(first)}` };
}

function TaskActions({
  task,
  record,
  prompt,
}: {
  task: BoardTask;
  record: TaskRecord;
  prompt: ReturnType<typeof usePrompt>;
}) {
  const main = mainAction(task, record);
  const act = (action: string) => {
    const question = action === "Answer" ? answer : prompts[action];
    if (question) prompt.ask(question);
    else prompt.tell(sent[action] ?? action);
  };
  const copy = (text: string, what: string) => async () =>
    prompt.tell((await copyFeedText(text)) ? `${what} copied.` : "The browser did not allow copying.");
  // What the button beside the menu does is not in the menu, and a running task cannot be started.
  const offered = record.actions.filter(
    (action) => action !== "Cancel task" && action !== main?.label && !(action === "Start" && isRunning(task)),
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
  return (
    <>
      {main && (
        <PanelBarButton
          primary
          label={main.hold ? `${main.label}. ${main.hold}` : main.label}
          aria-disabled={main.hold !== undefined}
          data-tip={main.hold}
          onClick={() => {
            if (!main.hold) act(main.label);
          }}
        >
          {main.label}
        </PanelBarButton>
      )}
      <PanelBarGroup>
        <Menu label="Task actions" entries={entries}>
          {(opener) => <PanelBarButton icon="more-horizontal" label="Task actions" {...opener} />}
        </Menu>
      </PanelBarGroup>
    </>
  );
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
            <More>· asked {formatAge(record.attention.minutesAgo)}</More>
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
            <StateIcon state={pr.queue ? "queued" : pr.state} />
            <span>#{pr.number}</span>
            <span className="mc-cut mc-quiet">
              {pr.queue
                ? `In merge queue · ${ordinal(pr.queue)}`
                : { open: "Open", merged: "Merged", closed: "Closed" }[pr.state]}
            </span>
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
  if (!objectives.length) return <Nothing>No objectives.</Nothing>;
  return (
    <>
      <Rows label="Objectives">
        {[...objectives]
          .sort((a, b) => a.position - b.position)
          .map((objective) => (
            <Row
              key={objective.id}
              icon={
                <StateIcon
                  state={objective.checked ? "passed" : "waiting"}
                  label={objective.checked ? "Checked" : "Not checked"}
                />
              }
              title={objective.title}
              note={[objective.area, objective.verify_note].filter(Boolean).join(" · ") || undefined}
            />
          ))}
      </Rows>
      <p className="mc-objectives-note">
        Checked means the implementer reported it done. The reviewer verifies each objective.
      </p>
    </>
  );
}

const agentStates = {
  Working: "running",
  Idle: "waiting",
  Done: "passed",
  Failed: "failed",
} as const satisfies Record<AgentRecord["state"], StateName>;

/** What an agent asks, or why it failed, stands under the page's title; the row says who it was. */
function Agents({ agents }: { agents: readonly AgentRecord[] }) {
  if (!agents.length) return <Nothing>No agent has started.</Nothing>;
  return (
    <Rows label="Agents">
      {agents.map((agent) => {
        const asks = agent.attention !== undefined && agent.state !== "Failed";
        return (
          <Row
            key={agent.role}
            icon={
              <span className="mc-agent-mark" data-provider={agent.provider}>
                <Icon name={agent.provider === "claudeAgent" ? "claude" : "openai"} />
              </span>
            }
            title={agent.role}
            note={
              <>
                {agent.model}
                {agent.usage &&
                  ` · ${formatCount(agent.usage.input)} in, ${formatCount(agent.usage.output)} out · $${agent.usage.cost.toFixed(2)}`}
              </>
            }
            end={
              <>
                <StateIcon state={asks ? "question" : agentStates[agent.state]} />
                {asks ? "Needs an answer" : agent.state}
              </>
            }
          />
        );
      })}
    </Rows>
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
  const place = { list: "Tasks", current: taskCrumb(id), onBack };
  const found = taskRecord(id);
  if (!found) return <MissingPage {...place}>This task is not in the lab’s fixtures.</MissingPage>;
  const { task, record } = found;
  const active = TABS.find((tab) => tab === section) ?? "brief";
  const pr = taskPullRequest(task);
  const leads: Partial<Record<StageName, () => void>> = {
    Review: () => onSection("evidence"),
    ...(pr && { Checks: () => onPr(pr.id, "checks"), PR: () => onPr(pr.id) }),
  };
  const evidence = evidenceCount(record);
  return (
    <DetailPage
      {...place}
      title={<h2>{task.title}</h2>}
      actions={<TaskActions task={task} record={record} prompt={prompt} />}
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
            {
              id: "objectives",
              label: "Objectives",
              count: checkedCount(task),
              of: task.objectives.length,
            },
            { id: "agents", label: "Agents", count: record.agents.length },
            { id: "evidence", label: "Evidence", count: evidence },
          ]}
        />
      }
    >
      {active === "brief" &&
        (task.brief.trim() ? (
          <div className="mc-detail-plain">
            <Prose source={task.brief} />
          </div>
        ) : (
          <Nothing>No brief.</Nothing>
        ))}
      {active === "objectives" && <Objectives objectives={task.objectives} />}
      {active === "agents" && <Agents agents={record.agents} />}
      {active === "evidence" &&
        (evidence ? <EvidenceList record={record} /> : <Nothing>Nothing is recorded yet.</Nothing>)}
    </DetailPage>
  );
}
