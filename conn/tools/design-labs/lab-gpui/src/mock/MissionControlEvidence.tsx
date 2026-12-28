// The Evidence tab of Mission Control's task page: what the Hub recorded, the newest first.
import type { ReactNode } from "react";
import { Glyph } from "./Glyph";
import { Row, Rows } from "./MissionControlRows";
import { Age } from "./MissionControlThreads";
import type { TaskRecord } from "./missionControlTasks";
import { StateIcon, type StateName } from "./StateIcon";
import "./MissionControlEvidence.css";

const short = (commit: string) => <code>{commit.slice(0, 12)}</code>;
const checks = { Passed: "passed", Failed: "failed", Unverified: "attention" } as const satisfies Record<string, StateName>;
const verdicts = { Approved: "passed", "Changes requested": "failed" } as const satisfies Record<string, StateName>;
/** "Open" is a pull request's word, and green: a finding that is open is unsolved. */
const findings = {
  Open: { state: "failed", words: "Not solved yet" },
  "Resolved by a later approval": { state: "passed", words: "Resolved by a later approval" },
  "Superseded by a later review": { state: "skipped", words: "Superseded by a later review" },
} as const satisfies Record<string, { state: StateName; words: string }>;

const newestFirst = <T,>(entries: readonly T[]) => [...entries].reverse();

/** Everything the tab shows, a row each. The tab's counter counts these, so the two are always equal. */
const rowsOf = (record: TaskRecord) => ({
  checks: newestFirst(record.checks),
  reviews: newestFirst(record.reviews),
  findings: newestFirst(record.findings),
  deliveries: newestFirst(record.deliveries),
  conversations: record.agents.filter((agent) => agent.history),
});
export const evidenceCount = (record: TaskRecord) =>
  Object.values(rowsOf(record)).reduce((sum, rows) => sum + rows.length, 0);

function Section({ title, children }: { title: string; children: ReactNode[] }) {
  if (!children.length) return null;
  return (
    <section className="mc-evidence-part" aria-label={title}>
      <h3>{title}</h3>
      <Rows>{children}</Rows>
    </section>
  );
}

export function EvidenceList({ record }: { record: TaskRecord }) {
  const rows = rowsOf(record);
  return (
    <>
      <Section title="Checks">
        {rows.checks.map((check) => (
          <Row
            key={check.commit}
            icon={<StateIcon state={checks[check.status]} />}
            title={check.status}
            detail={
              <>
                {short(check.commit)}
                {check.exit !== null && ` · exit ${check.exit}`}
              </>
            }
            note={check.summary}
            end={<Age minutes={check.minutesAgo} />}
          />
        ))}
      </Section>
      <Section title="Reviews">
        {rows.reviews.map((review) => (
          <Row
            key={review.commit}
            icon={<StateIcon state={verdicts[review.verdict]} />}
            title={review.verdict}
            detail={short(review.commit)}
            note={review.title}
            end={<Age minutes={review.minutesAgo} />}
          />
        ))}
      </Section>
      <Section title="Findings">
        {rows.findings.map((finding) => (
          <Row
            key={finding.description}
            icon={<StateIcon state={findings[finding.state].state} />}
            title={finding.category[0]!.toUpperCase() + finding.category.slice(1)}
            detail={findings[finding.state].words}
            note={finding.description}
            end={<Age minutes={finding.minutesAgo} />}
          />
        ))}
      </Section>
      <Section title="Deliveries">
        {rows.deliveries.map((delivery) => (
          <Row
            key={delivery.commit}
            icon={<Glyph name="commit" />}
            title="Delivered"
            detail={short(delivery.commit)}
            note={
              <>
                {delivery.summary}
                <br />
                Reported by the agent: {delivery.reported.join(", ")}
              </>
            }
            end={<Age minutes={delivery.minutesAgo} />}
          />
        ))}
      </Section>
      <Section title="Conversations">
        {rows.conversations.map((agent) => (
          <Row
            key={agent.role}
            icon={<Glyph name="thread" />}
            title={agent.role}
            detail={agent.history === "Complete" ? "Kept in full" : "Not available"}
          />
        ))}
      </Section>
    </>
  );
}
