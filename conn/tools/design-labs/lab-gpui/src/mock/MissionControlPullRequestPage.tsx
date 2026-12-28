// Mission Control's redesigned pull request page. The shipped one is `MissionControlPullRequest.tsx`,
// whose Checks, Timeline and Code tabs this page keeps.
import { useState } from "react";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { shortName } from "./generatedName";
import { Icon } from "./Icon";
import { MissionControlBreadcrumb } from "./MissionControlBreadcrumb";
import { Menu, type MenuEntry } from "./MissionControlMenu";
import { DetailPage, DetailTabs, usePrompt } from "./MissionControlPage";
import {
  FittingPills,
  LineDiff,
  Property,
  PropertyLink,
  PropertyList,
  StatePill,
} from "./MissionControlProperties";
import { CheckList } from "./MissionControlChecks";
import { Code, MarkdownBody, Reactions, Timeline } from "./MissionControlPullRequest";
import { plainStatus } from "./missionControlStatus";
import { PillButton, PillGroup } from "./PillButton";
import { Glyph } from "./Glyph";
import { StateIcon } from "./StateIcon";
import { taskRecord } from "./missionControlTasks";
import {
  checksSummary,
  findPullRequest,
  formatAge,
  PULL_REQUESTS,
  pullRequestId,
  type PullRequestRecord,
} from "./pullRequestFixture";
import { BOARD_NOW, BOARD_TASKS, taskKey, taskPullRequest } from "./tasksFixture";
import "./MissionControlPullRequestPage.css";

const TABS = ["description", "checks", "timeline", "code"] as const;

const methods = {
  squash: { choice: "Squash and merge", done: "Squashed and merged into main." },
  merge: { choice: "Create a merge commit", done: "Merged into main." },
  rebase: { choice: "Rebase and merge", done: "Rebased and merged into main." },
} as const;
type Method = keyof typeof methods;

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

function MergeButton({ pr, prompt }: { pr: PullRequestRecord; prompt: ReturnType<typeof usePrompt> }) {
  const [method, setMethod] = useState<Method>("squash");
  const hold = mergeHold(pr);
  return (
    <PillGroup>
      <PillButton
        className="mc-merge"
        // Stays focusable, so the reason can be read with the keyboard too.
        aria-disabled={hold !== undefined}
        aria-label={hold ? `Merge. ${hold}` : methods[method].choice}
        data-tip={hold ?? methods[method].choice}
        onClick={() => {
          if (!hold)
            prompt.ask({
              text: `${methods[method].choice} #${pr.number} into main?`,
              confirm: methods[method].choice,
              done: methods[method].done,
            });
        }}
      >
        <Icon name="merge" />
        Merge
      </PillButton>
      <Menu
        label="Merge method"
        look={{}}
        disabled={hold !== undefined}
        entries={Object.entries(methods).map(([id, entry]) => ({
          label: entry.choice,
          checked: id === method,
          run: () => setMethod(id as Method),
        }))}
      >
        <Icon name="chevron-down" />
      </Menu>
    </PillGroup>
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
    <PillButton
      variant="ghost"
      size="mini"
      round
      aria-label="Copy branch name"
      data-tip={copied ? "Copied" : "Copy branch name"}
      onClick={async () => setCopied(await copyFeedText(name))}
      onPointerLeave={() => setCopied(false)}
      onBlur={() => setCopied(false)}
    >
      <Icon name={copied ? "check" : "copy"} />
    </PillButton>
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

export function MissionControlPullRequestPage(props: Props) {
  const pr = findPullRequest(props.id);
  if (!pr)
    return (
      <article className="mc-detail">
        <MissionControlBreadcrumb list="Pull requests" current={pullRequestCrumb(props.id)} onBack={props.onBack} />
        <p className="mc-detail-missing">This pull request is not in the lab’s fixtures.</p>
      </article>
    );
  return <Page key={props.id} {...props} pr={pr} />;
}

function Page({ pr, section, file, onSection, onBack, onTask }: Props & { pr: PullRequestRecord }) {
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
  const unresolved = (pr.threads ?? []).filter((thread) => !thread.resolved).length;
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
              danger: true,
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
              danger: true,
              done: "Branch deleted.",
            }),
        },
  ];

  return (
    <DetailPage
      list="Pull requests"
      current={pullRequestCrumb(pullRequestId(pr))}
      onBack={onBack}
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
            <input
              aria-label="Title"
              value={titleDraft}
              autoFocus
              onChange={(event) => setTitleDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") setTitleDraft(null);
              }}
            />
            <PillButton type="submit" size="small">
              Save
            </PillButton>
            <PillButton size="small" onClick={() => setTitleDraft(null)}>
              Cancel
            </PillButton>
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
                look={{ variant: "ghost", size: "mini", round: true }}
                align="start"
                open={adding === "reviewers"}
                onClose={() => setAdding(null)}
                entries={picks(allReviewers, reviewers, setReviewers)}
              >
                <Icon name="edit" />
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
            <span className="mc-quiet">· updated {formatAge(pr.updated)}</span>
          </Property>
          <Property icon="folder-git" label="Repository">
            <span className="mc-cut">{pr.repo}</span>
          </Property>
          {(labels.length > 0 || adding === "labels") && (
            <Property icon="tag" original="layers" label="Labels">
              {labels.length > 0 && <FittingPills names={labels} />}
              <Menu
                label="Edit labels"
                look={{ variant: "ghost", size: "mini", round: true }}
                align="start"
                open={adding === "labels"}
                onClose={() => setAdding(null)}
                entries={picks(allLabels, labels, setLabels)}
              >
                <Icon name="edit" />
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
            { id: "checks", label: "Checks" },
            {
              id: "timeline",
              label: "Timeline",
              count: unresolved ? `${unresolved} open` : undefined,
              tone: "warning",
            },
            { id: "code", label: "Code" },
          ]}
        />
      }
    >
      <div className="mc-pr mc-detail-tab" data-tab={active}>
        {active === "description" &&
          (bodyDraft === null ? (
            <div className="mc-detail-plain">
              <MarkdownBody content={body} emptyText="No description." />
              <Reactions />
            </div>
          ) : (
            <div className="mc-detail-plain">
              <textarea
                rows={12}
                className="mc-pr-field mc-pr-field-mono"
                aria-label="Description"
                value={bodyDraft}
                autoFocus
                onChange={(event) => setBodyDraft(event.target.value)}
              />
              <div className="mc-pr-edit-actions">
                <PillButton size="small" onClick={() => setBodyDraft(null)}>
                  Cancel
                </PillButton>
                <PillButton
                  size="small"
                  variant="primary"
                  onClick={() => {
                    setBody(bodyDraft);
                    setBodyDraft(null);
                  }}
                >
                  Save
                </PillButton>
              </div>
            </div>
          ))}
        {active === "checks" && <CheckList checks={pr.checks ?? []} />}
        {active === "timeline" && (
          <Timeline
            pr={pr}
            onJump={(path) => onSection("code", path)}
            // What happened keeps its own sign; the last line shows the state it is in now.
            renderIcon={(name, isState) =>
              isState ? (
                <StateIcon state={pr.state === "open" ? (checks?.result ?? "open") : pr.state} />
              ) : (
                <Glyph name={name} />
              )
            }
          />
        )}
        {active === "code" && <Code pr={pr} file={file} onFile={(path) => onSection("code", path)} />}
      </div>
    </DetailPage>
  );
}
