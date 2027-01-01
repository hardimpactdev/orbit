// Mission Control's redesigned pull request page. The shipped one is `MissionControlPullRequest.tsx`.
import { useState } from "react";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { findPast } from "./mission-control/pull-requests/fixture";
import { InlineIconButton } from "./Button";
import { shortName } from "./generatedName";
import { Menu, type MenuEntry } from "./Menu";
import { CheckList } from "./MissionControlChecks";
import { Code } from "./MissionControlCode";
import { useLabChoice } from "./labState";
import { EditableProse, EditableTitle, titleProblem, useSavedText } from "./MissionControlEditable";
import { DetailPage, MissingPage, usePrompt } from "./MissionControlPage";
import { PanelBarButton, PanelBarGroup } from "./PanelBar";
import {
  FittingPills,
  LineDiff,
  More,
  Property,
  PropertyLink,
  PropertyList,
  StatePill,
} from "./MissionControlProperties";
import { Prose } from "./MissionControlProse";
import { plainStatus, REVIEWS } from "./missionControlStatus";
import { DetailTabs } from "./MissionControlTabs";
import { taskRecord } from "./missionControlTasks";
import { Reactions } from "./MissionControlThreads";
import { Timeline } from "./MissionControlTimeline";
import {
  checksSummary,
  commentCount,
  findPullRequest,
  formatAge,
  lookOf,
  ordinal,
  PULL_REQUESTS,
  pullRequestId,
  usualMerge,
  type MergeMethod,
  type PullRequestComment,
  type PullRequestRecord,
} from "./pullRequestFixture";
import { StateIcon } from "./StateIcon";
import { BOARD_NOW, BOARD_TASKS, taskKey, taskPullRequest } from "./tasksFixture";
import "./MissionControlPullRequestPage.css";

const TABS = ["description", "checks", "timeline", "code"] as const;

const methods = {
  squash: "Squash and merge",
  merge: "Create a merge commit",
  rebase: "Rebase and merge",
} as const satisfies Record<MergeMethod, string>;

/** Why it cannot be merged now, in the order a person would solve it. */
function mergeHold(pr: PullRequestRecord): string | undefined {
  const checks = checksSummary(pr);
  if (pr.conflicts) return "Conflicts with main";
  if (checks?.failed) return checks.failed === 1 ? "A check failed" : `${checks.failed} checks failed`;
  if (pr.review === "changes-requested") return "Changes are requested";
  if (pr.review === "review-required") return "Needs a review";
  if (checks?.result === "running") {
    const left = checks.total - checks.passed;
    const wait = `${left} ${left === 1 ? "check still runs" : "checks still run"}`;
    return pr.autoMerge ? `Merges by itself: ${wait}` : wait[0]!.toUpperCase() + wait.slice(1);
  }
  return undefined;
}

interface MainAction {
  readonly label: string;
  /** Why it cannot be done now. */
  readonly hold?: string | undefined;
  readonly run: () => void;
}
/** The one thing to do with a pull request in the state it is in, if there is one. */
function mainAction(pr: PullRequestRecord, prompt: ReturnType<typeof usePrompt>): MainAction | undefined {
  if (pr.state === "merged" || pr.queue) return undefined;
  if (pr.state === "closed") return { label: "Reopen", run: () => prompt.tell("Reopened.") };
  if (pr.state === "draft") return { label: "Ready for review", run: () => prompt.tell("Marked ready for review.") };
  if (pr.workflowsWait)
    return { label: "Approve workflows", run: () => prompt.tell("Approved. The workflows are starting.") };
  return {
    label: "Merge",
    hold: mergeHold(pr),
    // Asks how before it does; the project's usual way is chosen.
    run: () =>
      prompt.ask({
        text: `Merge #${pr.number} into main?`,
        confirm: "Merge",
        choice: { label: "Merge method", options: methods, usual: usualMerge(pr) },
        done: (method) => `Merged into main (${methods[method as MergeMethod].toLowerCase()}).`,
      }),
  };
}

const toggled = (list: readonly string[], name: string) =>
  list.includes(name) ? list.filter((entry) => entry !== name) : [...list, name];
const picks = (all: readonly string[], chosen: readonly string[], set: (names: readonly string[]) => void): MenuEntry[] =>
  all.map((name) => ({
    label: name,
    checked: chosen.includes(name),
    keepOpen: true,
    run: () => set(toggled(chosen, name)),
  }));
const allLabels = [...new Set(PULL_REQUESTS.flatMap((pr) => pr.labels.map((label) => label.name)))].sort();
const allReviewers = [...new Set(PULL_REQUESTS.flatMap((pr) => pr.reviewers))].sort();

function CopyBranch({ name }: { name: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <InlineIconButton
      icon={copied ? "check" : "copy"}
      label="Copy branch name"
      data-tip={copied ? "Copied" : "Copy branch name"}
      onClick={async () => setCopied(await copyFeedText(name))}
      onPointerLeave={() => setCopied(false)}
      onBlur={() => setCopied(false)}
    />
  );
}

/** What the breadcrumbs call the pull request. */
export function pullRequestCrumb(id: string) {
  const pr = findPullRequest(id) ?? findPast(id);
  return pr ? `#${pr.number}` : id;
}

interface Props {
  id: string;
  section: string;
  file: string;
  onSection: (section: string, file?: string) => void;
  onBack: () => void;
  onTask: (id: number) => void;
}

const placeOf = ({ id, onBack }: Props) => ({ list: "Pull requests", current: pullRequestCrumb(id), onBack });

export function MissionControlPullRequestPage(props: Props) {
  const pr = findPullRequest(props.id) ?? findPast(props.id);
  return pr ? (
    <Page key={props.id} {...props} record={pr} />
  ) : (
    <MissingPage {...placeOf(props)}>This pull request is not in the lab’s fixtures.</MissingPage>
  );
}

function Page({ record, ...props }: Props & { record: PullRequestRecord }) {
  const { section, file, onSection, onTask } = props;
  const [sent, setSent] = useState<readonly PullRequestComment[]>([]);
  const pr = sent.length ? { ...record, comments: [...(record.comments ?? []), ...sent] } : record;
  const prompt = usePrompt();
  const canEdit = useLabChoice("Mission Control", "access", "Pull request access", ["edit", "read only"]) === "edit";
  const title = useSavedText(pr.title);
  const body = useSavedText(pr.body);
  const [bodyDraft, setBodyDraft] = useState<string | null>(null);
  const [behind, setBehind] = useState(pr.behindBy ?? 0);
  const [labels, setLabels] = useState<readonly string[]>(() => pr.labels.map((label) => label.name));
  const [reviewers, setReviewers] = useState(pr.reviewers);
  // A row that has no value yet, opened from the menu to give it one.
  const [adding, setAdding] = useState<"labels" | "reviewers" | null>(null);
  const active = TABS.find((tab) => tab === section) ?? "description";
  const isOpen = pr.state === "open" || pr.state === "draft";
  const checks = checksSummary(pr);
  const review = pr.review && REVIEWS[pr.review];
  const task = BOARD_TASKS.find((entry) => entry.pr === pr.number && taskPullRequest(entry)?.id === pullRequestId(pr));
  const taskStatus = task && plainStatus(task, taskRecord(task.id)!.record, BOARD_NOW);

  const main = mainAction(pr, prompt);
  const hold = canEdit ? main?.hold : "You can only read this repository";
  const say = (label: string, done: string): MenuEntry => ({ label, run: () => prompt.tell(done) });
  /** Asks first: it cannot simply be undone. */
  const risky = (label: string, text: string, done: string): MenuEntry => ({
    label,
    danger: true,
    run: () => prompt.ask({ text, confirm: label, destructive: true, done }),
  });
  // Nothing here that the page shows already, and nothing that cannot be done now.
  const groups: MenuEntry[][] = [
    [
      ...(pr.queue ? [say("Remove from queue", "Removed from the merge queue.")] : []),
      ...(pr.state === "open" && !pr.queue
        ? [
            say("Convert to draft", "Converted to a draft."),
            pr.autoMerge ? say("Turn off auto-merge", "Auto-merge is off.") : say("Turn on auto-merge", "Auto-merge is on."),
          ]
        : []),
      ...(pr.state === "merged"
        ? [
            {
              label: "Revert…",
              run: () =>
                prompt.ask({
                  text: `Open a pull request that reverts #${pr.number}?`,
                  confirm: "Revert",
                  done: "A pull request that reverts this one is being opened.",
                }),
            },
          ]
        : []),
      ...(isOpen && !review && !reviewers.length ? [{ label: "Request reviewers", run: () => setAdding("reviewers") }] : []),
      ...(pr.state !== "merged" && !labels.length ? [{ label: "Add labels", run: () => setAdding("labels") }] : []),
    ],
    [
      ...(isOpen ? [risky("Close pull request", `Close #${pr.number} without merging it?`, "Closed.")] : []),
      ...(pr.state === "merged" ? [risky("Delete branch", `Delete the branch of #${pr.number}?`, "Branch deleted.")] : []),
    ],
  ];
  const entries = groups.filter((group) => group.length).flatMap((group, i): MenuEntry[] => (i ? ["separator", ...group] : group));
  const openInBrowser = () => window.open(`https://example.com/${pr.repo}/pull/${pr.number}`, "_blank", "noopener");

  return (
    <DetailPage
      {...placeOf(props)}
      title={canEdit ? <EditableTitle text={title} /> : <h2>{title.value}</h2>}
      actions={
        <>
          <PanelBarGroup>
            <PanelBarButton icon="external-link" label="Open in browser" data-tip="Open in browser" onClick={openInBrowser}>
              <span className="lab-if-wide">Open in browser</span>
            </PanelBarButton>
          </PanelBarGroup>
          {main && (
            <PanelBarButton
              primary
              label={hold ? `${main.label}. ${hold}` : main.label}
              // Stays focusable, so the reason can be read with the keyboard too.
              aria-disabled={hold !== undefined}
              {...(hold ? { "data-tip": hold } : {})}
              onClick={() => {
                if (!hold) main.run();
              }}
            >
              {main.label}
            </PanelBarButton>
          )}
          {canEdit && entries.length > 0 && (
            <PanelBarGroup>
              <Menu label="Pull request actions" entries={entries}>
                {(opener) => <PanelBarButton icon="more-horizontal" label="Pull request actions" {...opener} />}
              </Menu>
            </PanelBarGroup>
          )}
        </>
      }
      notices={
        <>
          {titleProblem(title)}
          {prompt.view}
        </>
      }
      properties={
        <PropertyList>
          <Property icon="pull-request" label="Status">
            <StatePill state={lookOf(pr)} />
            {pr.queue && <span className="mc-quiet">{ordinal(pr.queue)} in line</span>}
            {isOpen && pr.conflicts && <span className="mc-warn">Conflicts with main</span>}
            {isOpen && pr.autoMerge && <span className="mc-quiet">Auto-merge on</span>}
          </Property>
          {task && taskStatus && (
            <Property icon="checklist" label="Task">
              <PropertyLink onClick={() => onTask(task.id)} tip={taskStatus.text}>
                {taskStatus.state && <StateIcon state={taskStatus.state} />}
                <span>{taskKey(task)}</span>
              </PropertyLink>
            </Property>
          )}
          {pr.workflowsWait && (
            <Property icon="check-circle" label="Checks">
              <StateIcon state="paused" />
              <span className="mc-cut">Workflows wait for approval</span>
            </Property>
          )}
          {checks && (
            <Property icon="check-circle" label="Checks">
              <PropertyLink
                onClick={() => onSection("checks")}
                tip={`${checks.passed} of ${checks.total} checks passed`}
              >
                <StateIcon state={checks.result} />
                <span>
                  {checks.result === "failed"
                    ? `${checks.failed} failed`
                    : `${checks.passed}/${checks.total} ${checks.result}`}
                </span>
              </PropertyLink>
            </Property>
          )}
          {(review || reviewers.length > 0 || adding === "reviewers") && (
            <Property icon="users" label="Review">
              {review && (
                <>
                  <StateIcon state={review.state} />
                  <span>{review.text}</span>
                </>
              )}
              {reviewers.length > 0 &&
                (review ? (
                  <More tip={reviewers.join(", ")}>· {reviewers.join(", ")}</More>
                ) : (
                  <span className="mc-cut" data-tip={reviewers.join(", ")}>
                    {reviewers.join(", ")}
                  </span>
                ))}
              {canEdit && isOpen && (
                <Menu
                  label="Request reviewers"
                  align="start"
                  open={adding === "reviewers"}
                  onClose={() => setAdding(null)}
                  entries={picks(allReviewers, reviewers, setReviewers)}
                >
                  {(opener) => <InlineIconButton icon="edit" label="Request reviewers" {...opener} />}
                </Menu>
              )}
            </Property>
          )}
          <Property icon="file-diff" label="Changes">
            <PropertyLink onClick={() => onSection("code")}>
              <LineDiff added={pr.added} removed={pr.removed} />
              {pr.files && (
                <span className="mc-quiet">
                  · {pr.files.length} {pr.files.length === 1 ? "file" : "files"}
                </span>
              )}
            </PropertyLink>
          </Property>
          <Property icon="branch" label="Branch">
            <span className="mc-cut" data-tip={pr.branch}>
              {shortName(pr.branch)}
            </span>
            <CopyBranch name={pr.branch} />
            <span className="mc-quiet mc-target">→ main</span>
            {behind > 0 && <span className="mc-quiet">· {behind} behind</span>}
            {behind > 0 && canEdit && (
              <PropertyLink
                action
                onClick={() => {
                  setBehind(0);
                  prompt.tell("The branch is being updated from main.");
                }}
              >
                Update
              </PropertyLink>
            )}
          </Property>
          <Property icon="agent" label="Author">
            <span className="mc-cut">{pr.author}</span>
            <More>· updated {formatAge(pr.updated)}</More>
          </Property>
          <Property icon="folder-git" label="Repository">
            <span className="mc-cut">{pr.repo}</span>
          </Property>
          {(labels.length > 0 || adding === "labels") && (
            <Property icon="tag" original="layers" label="Labels">
              {labels.length > 0 && <FittingPills names={labels} />}
              {canEdit && (
                <Menu
                  label="Edit labels"
                  align="start"
                  open={adding === "labels"}
                  onClose={() => setAdding(null)}
                  entries={picks(allLabels, labels, setLabels)}
                >
                  {(opener) => <InlineIconButton icon="edit" label="Edit labels" {...opener} />}
                </Menu>
              )}
            </Property>
          )}
        </PropertyList>
      }
      tabs={
        <DetailTabs
          label="Pull request"
          active={active}
          onSelect={onSection}
          tabs={[
            { id: "description", label: "Description" },
            { id: "checks", label: "Checks", count: checks?.passed, of: checks?.total ?? 0 },
            { id: "timeline", label: "Timeline", count: commentCount(pr) },
            { id: "code", label: "Code", count: pr.files?.length },
          ]}
        />
      }
    >
      {active === "description" && (
        <div className="mc-detail-plain">
          {canEdit ? (
            <EditableProse
              label="Description"
              text={body}
              draft={bodyDraft}
              onDraft={setBodyDraft}
              empty="Add a description"
            />
          ) : body.value.trim() ? (
            <Prose source={body.value} />
          ) : (
            <p className="mc-quiet">No description.</p>
          )}
          {bodyDraft === null && <Reactions />}
        </div>
      )}
      {active === "checks" && <CheckList pr={pr} />}
      {active === "timeline" && (
        <Timeline
          pr={pr}
          onComment={(comment) => setSent([...sent, comment])}
          onJump={(path) => onSection("code", path)}
        />
      )}
      {active === "code" && <Code pr={pr} file={file} onFile={(path) => onSection("code", path)} />}
    </DetailPage>
  );
}
