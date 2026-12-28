// A task's way from review to a verified deployment, as one quiet line of stages.
import { Fragment, useLayoutEffect, useRef } from "react";
import { Icon } from "./Icon";
import { StateIcon, toneOf, type StateName } from "./StateIcon";
import { isOver, reviewState } from "./missionControlStatus";
import { STAGES, type Revision, type TaskRecord } from "./missionControlTasks";
import { checksSummary, formatAge, ordinal, type PullRequestRecord } from "./pullRequestFixture";
import "./MissionControlDelivery.css";

export type StageName = (typeof STAGES)[number];
interface Stage {
  readonly name: StageName;
  readonly state: "passed" | "active" | "failed" | "blocked" | "pending" | "skipped";
  /** Shown only while the stage is active, failed or blocked. */
  readonly word?: string;
  /** The word where the line has no room for the whole one. */
  readonly short?: string;
  readonly tip: string;
  /** The pull request's own state, where the stage is one. */
  readonly look?: StateName;
}

const looks: Record<Stage["state"], StateName> = {
  passed: "passed",
  active: "running",
  failed: "failed",
  blocked: "attention",
  pending: "waiting",
  skipped: "skipped",
};

/** A stage that is under way, failed or blocked says so in words. */
const speaks = (stage: Stage) => stage.state === "active" || stage.state === "failed" || stage.state === "blocked";

/** The stages a project may not have. Every other one keeps its place in the line. */
const OPTIONAL: readonly StageName[] = ["Preview", "Deploy", "Verify"];

/** The stages of a revision, with what is known about each. */
function stagesOf(revision: Revision, record: TaskRecord, pr: PullRequestRecord | undefined): Stage[] {
  const sha = `commit ${revision.commit.slice(0, 12)}`;
  const at = (minutesAgo: number) => `${formatAge(minutesAgo)} · ${sha}`;
  const over = isOver(revision, pr);
  /** How the revision ended before a stage had its turn. */
  const ended = !revision.current ? "Replaced" : pr?.state === "closed" ? "Closed" : "Merged";

  const review = (): Stage => {
    const recorded = record.reviews.find((entry) => entry.commit === revision.commit);
    const verdict = (words: string) => {
      if (recorded) return `${words} ${at(recorded.minutesAgo)}`;
      return revision.stages[0] === "not-applicable" && pr ? `${words} on #${pr.number}` : `${words} · ${sha}`;
    };
    const name = "Review";
    switch (reviewState(revision, record, pr)) {
      case "waiting":
        return { name, state: "pending", tip: "Not reviewed yet" };
      case "in-progress":
        return { name, state: "active", word: "In progress", tip: `In progress · ${sha}` };
      case "approved":
        return { name, state: "passed", tip: verdict("Approved") };
      case "changes-requested":
        return {
          name,
          state: "failed",
          word: "Changes requested",
          short: "Changes",
          tip: verdict("Changes requested"),
        };
      case "blocked":
        return { name, state: "blocked", word: "Blocked", tip: verdict("Blocked") };
      case "none":
        return { name, state: "skipped", tip: `${ended} without a review` };
    }
  };

  const checks = (): Stage => {
    const name = "Checks";
    const state = revision.stages[1];
    const recorded = record.checks.find((entry) => entry.commit === revision.commit);
    const live = !over && pr ? checksSummary(pr) : undefined;
    if (state === "failed")
      return {
        name,
        state,
        word: "Failed",
        tip: recorded ? `${recorded.summary} ${at(recorded.minutesAgo)}` : `Failed · ${sha}`,
      };
    // The pull request knows about its running checks before the revision records their result.
    if (live?.result === "running")
      return {
        name,
        state: "active",
        word: `${live.passed}/${live.total}`,
        tip: `${live.passed} of ${live.total} checks passed, the rest still run`,
      };
    if (state === "passed")
      return { name, state, tip: recorded ? `${recorded.summary} ${at(recorded.minutesAgo)}` : `Passed · ${sha}` };
    return over
      ? { name, state: "skipped", tip: `${ended} without checks` }
      : { name, state: "pending", tip: "Not started" };
  };

  return STAGES.flatMap((name, index): Stage[] => {
    if (name === "Review") return [review()];
    if (name === "Checks") return [checks()];
    const state = revision.stages[index]!;
    // An earlier revision ends where the next one replaced it.
    if (state === "superseded") return [];
    if (state === "not-applicable") {
      if (OPTIONAL.includes(name)) return [];
      return over
        ? [{ name, state: "skipped", tip: `${ended} without this step` }]
        : [{ name, state: "pending", tip: "Not started" }];
    }
    if (name === "PR") {
      const number = pr ? `#${pr.number} ` : "";
      const published = `published ${at(revision.minutesAgo)}`;
      // Nothing works on an open pull request, so it is not blue: it has the pull request's own icon.
      if (state === "passed") return [{ name, state, look: "merged", tip: `${number}merged` }];
      if (state === "failed" || pr?.state === "closed")
        return [{ name, state: "failed", look: "closed", word: "Closed", tip: `${number}closed · ${published}` }];
      if (state !== "active") return [{ name, state, tip: "Not opened yet" }];
      return pr?.state === "draft"
        ? [{ name, state, look: "draft", word: "Draft", tip: `${number}draft · ${published}` }]
        : [{ name, state, look: "open", word: "Open", tip: `${number}open · ${published}` }];
    }
    if (name === "Queue" && !over && pr?.queue)
      return [{ name, state: "active", look: "queued", word: `${ordinal(pr.queue)} in line`, tip: `${ordinal(pr.queue)} in the merge queue` }];
    const done = { Queue: "Passed the merge queue", Merge: "Merged", Deploy: "Deployed", Verify: "Verified" };
    return [
      {
        name,
        state,
        word: state === "active" ? "Now" : state === "blocked" ? "Blocked" : "Failed",
        tip:
          state === "passed"
            ? (done[name as keyof typeof done] ?? "Passed")
            : state === "pending"
              ? "Not started"
              : "Look at the task’s evidence",
      },
    ];
  });
}

function StageLine({
  stages,
  label,
  onStage,
}: {
  stages: readonly Stage[];
  label: string;
  onStage?: ((stage: StageName) => (() => void) | undefined) | undefined;
}) {
  const line = useRef<HTMLOListElement>(null);
  // With nothing under way or failed, the line names the last stage it reached.
  const reached = stages.some(speaks) ? undefined : stages.findLast((stage) => stage.state === "passed");
  // What went wrong, else what is under way; that the pull request is open says the least.
  const loudest =
    stages.find((stage) => stage.state === "failed" || stage.state === "blocked") ??
    stages.find((stage) => speaks(stage) && stage.name !== "PR") ??
    stages.find(speaks);
  // Takes the first step whose line fits: every label, no quiet labels, short words, only the loudest word
  useLayoutEffect(() => {
    const element = line.current;
    if (!element) return;
    const fit = () => {
      for (let step = 0; step < 4; step++) {
        element.dataset.step = String(step);
        if (element.scrollWidth <= element.clientWidth) return;
      }
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(element);
    return () => observer.disconnect();
  });
  return (
    <ol className="mc-stages" ref={line} aria-label={label}>
      {stages.map((stage, index) => {
        const look = stage.look ?? looks[stage.state];
        const open = onStage?.(stage.name);
        const content = (
          <>
            <StateIcon state={look} />
            <span className="mc-stage-label">{stage.name}</span>
            {speaks(stage) && (
              <span className="mc-stage-word" data-state-tone={toneOf(look)}>
                {stage.short ? (
                  <>
                    <span data-long>{stage.word}</span>
                    <span data-short>{stage.short}</span>
                  </>
                ) : (
                  stage.word
                )}
              </span>
            )}
          </>
        );
        const tip = `${stage.name}: ${stage.tip}`;
        return (
          <Fragment key={stage.name}>
            {index > 0 && <li className="mc-stage-rule" role="presentation" aria-hidden="true" />}
            <li
              data-state={stage.state}
              data-speaks={speaks(stage) || undefined}
              data-loudest={stage === loudest || undefined}
              data-reached={stage === reached || undefined}
            >
              {open ? (
                <button type="button" data-tip={tip} aria-label={tip} onClick={open}>
                  {content}
                </button>
              ) : (
                <span className="mc-stage" data-tip={tip} aria-label={tip}>
                  {content}
                </span>
              )}
            </li>
          </Fragment>
        );
      })}
    </ol>
  );
}

export function Delivery({
  record,
  pr,
  onStage,
}: {
  record: TaskRecord;
  pr: PullRequestRecord | undefined;
  /** Where a stage of the current revision leads, if anywhere. */
  onStage: (stage: StageName) => (() => void) | undefined;
}) {
  const current = record.revisions.at(-1);
  if (!current) return null;
  const earlier = record.revisions.slice(0, -1).reverse();
  const name = (revision: Revision) => `Revision ${revision.number} · ${formatAge(revision.minutesAgo)}`;
  return (
    <section className="mc-delivery-line" aria-label="Delivery">
      {earlier.length > 0 && <h3>{name(current)}</h3>}
      <StageLine stages={stagesOf(current, record, pr)} label={name(current)} onStage={onStage} />
      {earlier.length > 0 && (
        <details>
          <summary>
            <span>
              <Icon name="chevron-right" />
            </span>
            {earlier.length} earlier revision{earlier.length > 1 && "s"}
          </summary>
          {earlier.map((revision) => (
            <div key={revision.number}>
              <h3>{name(revision)}</h3>
              <StageLine stages={stagesOf(revision, record, pr)} label={name(revision)} />
            </div>
          ))}
        </details>
      )}
    </section>
  );
}
