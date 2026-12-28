// Mission Control's redesigned pull request page. The shipped one is `MissionControlPullRequest.tsx`.
import { useState } from "react";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { Button, InlineIconButton } from "./Button";
import { TextArea, TextField } from "./Field";
import { shortName } from "./generatedName";
import { Menu, type MenuEntry } from "./Menu";
import { CheckList } from "./MissionControlChecks";
import { Code } from "./MissionControlCode";
import { DetailPage, FormActions, MissingPage, usePrompt } from "./MissionControlPage";
import {
  FittingPills,
  LineDiff,
  Property,
  PropertyLink,
  PropertyList,
  StatePill,
} from "./MissionControlProperties";
import { Prose } from "./MissionControlProse";
import { plainStatus } from "./missionControlStatus";
import { DetailTabs } from "./MissionControlTabs";
import { taskRecord } from "./missionControlTasks";
import { Reactions } from "./MissionControlThreads";
import { Timeline } from "./MissionControlTimeline";
import {
  checksSummary,
  commentCount,
  findPullRequest,
  formatAge,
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
  if (pr.state === "draft") return "Still a draft";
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

/** Asks how to merge before it does; the project's usual way is chosen. */
function MergeButton({ pr, prompt }: { pr: PullRequestRecord; prompt: ReturnType<typeof usePrompt> }) {
  const hold = mergeHold(pr);
  return (
    <Button
      icon="merge"
      // Stays focusable, so the reason can be read with the keyboard too.
      aria-disabled={hold !== undefined}
      {...(hold ? { "aria-label": `Merge. ${hold}`, "data-tip": hold } : {})}
      onClick={() => {
        if (hold) return;
        prompt.ask({
          text: `Merge #${pr.number} into main?`,
          confirm: "Merge",
          choice: { label: "Merge method", options: methods, usual: usualMerge(pr) },
          done: (method) => `Merged into main (${methods[method as MergeMethod].toLowerCase()}).`,
        });
      }}
    >
      Merge
    </Button>
  );
}

const reviews = {
  approved: { text: "Approved", state: "passed" },
  "changes-requested": { text: "Changes requested", state: "failed" },
  "review-required": { text: "Review required", state: "waiting" },
} as const;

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
  const pr = findPullRequest(id);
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
  const pr = findPullRequest(props.id);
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
  const [title, setTitle] = useState(pr.title);
  const [body, setBody] = useState(pr.body);
  const [titleDraft, setTitleDraft] = useState<string | null>(null);
  const [bodyDraft, setBodyDraft] = useState<string | null>(null);
  const [labels, setLabels] = useState<readonly string[]>(() => pr.labels.map((label) => label.name));
  const [reviewers, setReviewers] = useState(pr.reviewers);
  // A row that has no value yet, opened from the menu to give it one.
  const [adding, setAdding] = useState<"labels" | "reviewers" | null>(null);
  const active = TABS.find((tab) => tab === section) ?? "description";
  const isOpen = pr.state === "open" || pr.state === "draft";
  const checks = checksSummary(pr);
  const review = pr.review && reviews[pr.review];
  const task = BOARD_TASKS.find((entry) => entry.pr === pr.number && taskPullRequest(entry)?.id === pullRequestId(pr));
  const taskStatus = task && plainStatus(task, taskRecord(task.id)!.record, BOARD_NOW);

  const change: MenuEntry[] = isOpen
    ? [
        pr.state === "draft"
          ? { label: "Mark ready for review", run: () => prompt.tell("Marked ready for review.") }
          : { label: "Convert to draft", run: () => prompt.tell("Converted to a draft.") },
        ...(pr.behindBy
          ? [
              {
                label: "Update branch",
                hint: `${pr.behindBy} behind main`,
                run: () => prompt.tell("The branch is being updated from main."),
              },
              { label: "Rebase branch", run: () => prompt.tell("The branch is being rebased on main.") },
            ]
          : []),
        pr.autoMerge
          ? { label: "Turn off auto-merge", run: () => prompt.tell("Auto-merge is off.") }
          : { label: "Turn on auto-merge", run: () => prompt.tell("Auto-merge is on.") },
      ]
    : pr.state === "closed"
      ? [{ label: "Reopen pull request", run: () => prompt.tell("Reopened.") }]
      : [
          {
            label: "Revert…",
            run: () =>
              prompt.ask({
                text: `Open a pull request that reverts #${pr.number}?`,
                confirm: "Revert",
                done: "A pull request that reverts this one is being opened.",
              }),
          },
        ];
  const entries: MenuEntry[] = [
    { label: "Refresh", run: () => prompt.tell("Refreshed.") },
    { label: "Open in browser" },
    "separator",
    { label: "Edit title", run: () => setTitleDraft(title) },
    {
      label: "Edit description",
      run: () => {
        setBodyDraft(body);
        onSection("description");
      },
    },
    ...(reviewers.length || pr.review ? [] : [{ label: "Request reviewers", run: () => setAdding("reviewers") }]),
    ...(labels.length ? [] : [{ label: "Add labels", run: () => setAdding("labels") }]),
    "separator",
    ...change,
    "separator",
    isOpen
      ? {
          label: "Close pull request",
          danger: true,
          run: () =>
            prompt.ask({
              text: `Close #${pr.number} without merging it?`,
              confirm: "Close pull request",
              destructive: true,
              done: "Closed.",
            }),
        }
      : {
          label: "Delete branch",
          danger: true,
          run: () =>
            prompt.ask({
              text: `Delete the branch of #${pr.number}?`,
              confirm: "Delete branch",
              destructive: true,
              done: "Branch deleted.",
            }),
        },
  ];

  return (
    <DetailPage
      {...placeOf(props)}
      title={
        titleDraft === null ? (
          <h2>{title}</h2>
        ) : (
          <form
            className="mc-title-form"
            onSubmit={(event) => {
              event.preventDefault();
              if (titleDraft.trim()) setTitle(titleDraft.trim());
              setTitleDraft(null);
            }}
          >
            <TextField
              label="Title"
              value={titleDraft}
              autoFocus
              onChange={(event) => setTitleDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") setTitleDraft(null);
              }}
            />
            <FormActions confirm="Save" disabled={!titleDraft.trim()} onCancel={() => setTitleDraft(null)} />
          </form>
        )
      }
      actions={
        titleDraft === null && (
          <>
            {isOpen && <MergeButton pr={pr} prompt={prompt} />}
            <Menu label="Pull request actions" entries={entries} />
          </>
        )
      }
      notices={prompt.view}
      properties={
        <PropertyList>
          <Property icon="pull-request" label="Status">
            <StatePill state={pr.state} />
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
              {reviewers.length > 0 && (
                <span className={review ? "mc-cut mc-quiet" : "mc-cut"} data-tip={reviewers.join(", ")}>
                  {review && "· "}
                  {reviewers.join(", ")}
                </span>
              )}
              <Menu
                label="Request reviewers"
                align="start"
                open={adding === "reviewers"}
                onClose={() => setAdding(null)}
                entries={picks(allReviewers, reviewers, setReviewers)}
              >
                {(opener) => <InlineIconButton icon="edit" label="Request reviewers" {...opener} />}
              </Menu>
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
            <span className="mc-quiet">→ main</span>
            <CopyBranch name={pr.branch} />
          </Property>
          <Property icon="agent" label="Author">
            <span className="mc-cut">{pr.author}</span>
            <span className="mc-quiet mc-gives">· updated {formatAge(pr.updated)}</span>
          </Property>
          <Property icon="folder-git" label="Repository">
            <span className="mc-cut">{pr.repo}</span>
          </Property>
          {(labels.length > 0 || adding === "labels") && (
            <Property icon="tag" original="layers" label="Labels">
              {labels.length > 0 && <FittingPills names={labels} />}
              <Menu
                label="Edit labels"
                align="start"
                open={adding === "labels"}
                onClose={() => setAdding(null)}
                entries={picks(allLabels, labels, setLabels)}
              >
                {(opener) => <InlineIconButton icon="edit" label="Edit labels" {...opener} />}
              </Menu>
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
          {bodyDraft !== null ? (
            <form
              className="mc-body-form"
              onSubmit={(event) => {
                event.preventDefault();
                setBody(bodyDraft);
                setBodyDraft(null);
              }}
            >
              <TextArea
                label="Description"
                rows={12}
                value={bodyDraft}
                autoFocus
                onChange={(event) => setBodyDraft(event.target.value)}
              />
              <FormActions confirm="Save" onCancel={() => setBodyDraft(null)} />
            </form>
          ) : (
            <>
              {body.trim() ? <Prose source={body} /> : <p className="mc-quiet">No description.</p>}
              <Reactions />
            </>
          )}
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
