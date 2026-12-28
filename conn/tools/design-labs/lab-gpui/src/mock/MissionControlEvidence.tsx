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
  return (
    <>
      <Section title="Checks">
        {newestFirst(record.checks).map((check) => (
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
        {newestFirst(record.reviews).map((review) => (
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
        {newestFirst(record.findings).map((finding) => (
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
        {newestFirst(record.deliveries).map((delivery) => (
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
        {record.agents
          .filter((agent) => agent.history)
          .map((agent) => (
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
