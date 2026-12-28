// A task's way from review to a verified deployment, as one quiet line of stages.
import { Fragment, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "./Icon";
import { StateIcon, type Tone } from "./MissionControlProperties";
import { STAGES, type Revision, type StageState, type TaskRecord } from "./missionControlTasks";
import { checksSummary, formatAge, type PullRequestRecord } from "./pullRequestFixture";
import "./MissionControlDelivery.css";

export type StageName = (typeof STAGES)[number];
interface Stage {
  readonly name: StageName;
  readonly state: Exclude<StageState, "superseded" | "not-applicable">;
  /** Shown only while the stage is active, failed or blocked. */
  readonly word: string;
  readonly tip: string;
}

const looks: Record<Stage["state"], { icon: string; tone: Tone }> = {
  passed: { icon: "check", tone: "good" },
  active: { icon: "circle-dashed-dot", tone: "busy" },
  failed: { icon: "error-circle", tone: "bad" },
  blocked: { icon: "error-circle", tone: "warning" },
  pending: { icon: "circle", tone: "quiet" },
};

/** A stage that is under way, failed or blocked says so in words. */
const speaks = (stage: Stage) => stage.state !== "passed" && stage.state !== "pending";

/** The stages that apply, with what is known about each. */
function stagesOf(revision: Revision, record: TaskRecord, pr: PullRequestRecord | undefined): Stage[] {
  const at = (minutesAgo: number) => `${formatAge(minutesAgo)} · commit ${revision.commit.slice(0, 12)}`;
  const review = record.reviews.find((entry) => entry.commit === revision.commit);
  const check = record.checks.find((entry) => entry.commit === revision.commit);
  const checks = revision.current && pr ? checksSummary(pr) : undefined;
  return STAGES.flatMap((name, index): Stage[] => {
    const state = revision.stages[index]!;
    if (state === "superseded" || state === "not-applicable") return [];
    if (name === "Review")
      return [
        {
          name,
          state,
          word: "Failed",
          tip: review
            ? `${review.verdict} ${at(review.minutesAgo)}`
            : state === "passed"
              ? `Approved · commit ${revision.commit.slice(0, 12)}`
              : "Not reviewed yet",
        },
      ];
    if (name === "Checks") {
      // The pull request knows its running checks before the revision records a result.
      if (state === "pending" && checks?.result === "running")
        return [
          {
            name,
            state: "active",
            word: `${checks.passed}/${checks.total}`,
            tip: `${checks.passed} of ${checks.total} checks passed, the rest still run`,
          },
        ];
      return [
        { name, state, word: "Failed", tip: check ? `${check.summary} ${at(check.minutesAgo)}` : "No result yet" },
      ];
    }
    if (name === "PR") {
      const number = pr ? `#${pr.number} ` : "";
      return [
        {
          name,
          state,
          word: state === "failed" ? "Closed" : "Open",
          tip: state === "passed" ? `${number}merged` : `${number}${state === "failed" ? "closed" : "open"} · published ${at(revision.minutesAgo)}`,
        },
      ];
    }
    const done = { Queue: "Passed the merge queue", Merge: "Merged", Deploy: "Deployed", Verify: "Verified" };
    return [
      {
        name,
        state,
        word: state === "active" ? "Now" : state === "blocked" ? "Blocked" : "Failed",
        tip: state === "passed" ? (done[name as keyof typeof done] ?? "Passed") : state === "pending" ? "Not started" : "Look at the task’s evidence",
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
  const [compact, setCompact] = useState(false);
  const full = useRef(0);
  // With nothing under way or failed, the line names the last stage it reached.
  const reached = stages.some(speaks) ? undefined : stages.findLast((stage) => stage.state === "passed");
  // Drops the quiet labels when the whole line does not fit, and brings them back when it does
  useLayoutEffect(() => {
    const element = line.current;
    if (!element) return;
    const fit = () => {
      setCompact((now) => {
        if (!now) full.current = element.scrollWidth;
        return now ? element.clientWidth < full.current : element.scrollWidth > element.clientWidth;
      });
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(element);
    return () => observer.disconnect();
  }, [stages]);
  return (
    <ol className="mc-stages" ref={line} data-compact={compact || undefined} aria-label={label}>
      {stages.map((stage, index) => {
        const look = looks[stage.state];
        const open = onStage?.(stage.name);
        const content = (
          <>
            <StateIcon name={look.icon} tone={look.tone} />
            <span className="mc-stage-label">{stage.name}</span>
            {speaks(stage) && (
              <span className="mc-stage-word" data-tone={look.tone}>
                {stage.word}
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
            <Icon name="chevron-right" />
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
