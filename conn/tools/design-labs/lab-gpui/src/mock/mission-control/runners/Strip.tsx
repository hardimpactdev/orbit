// The latest runs of a workflow, side by side: how long each took, and which failed. Whether it became slower, and since
// when it fails, is seen before it is read.
import { moment } from "../recording/words";
import { tookOf, type Pass, type Record } from "./reading";
import { about, refOf } from "./words";

const WIDE = 5;
const GAP = 1;
const HIGH = 18;
const toneOf = ({ failed, ended }: Pass) => (failed ? "failed" : ended === undefined ? "runs" : "done");

export function Strip({ record: { passes, usual = 0, workflow, failed, over }, now, most }: { record: Record; now: number; most: number }) {
  const times = passes.map((pass) => tookOf(pass, now) ?? 0);
  // Its own scale, on which what is usual is never higher than two thirds
  const top = Math.max(1, usual * 1.5, ...times);
  return (
    <svg className="mcx-runners-strip" width={most * (WIDE + GAP) - GAP} height={HIGH} role="img" aria-label={`The latest ${passes.length} runs of ${workflow.project} ${workflow.name}: ${failed} of ${over} failed${usual ? `, usually ${about(usual)}` : ""}.`}>
      {passes.map((pass, index) => {
        const x = (most - passes.length + index) * (WIDE + GAP);
        const high = Math.max(2, Math.round((times[index]! / top) * HIGH));
        return (
          <g key={pass.run.id} data-tip={`${refOf(pass.run)} · ${pass.failed ? "failed after " : pass.ended === undefined ? "runs for " : ""}${about(times[index]!)} · ${moment(pass.started ?? pass.created, now)}`}>
            <rect x={x} width={WIDE + GAP} height={HIGH} fill="transparent" />
            <rect className="mcx-runners-bar" data-tone={toneOf(pass)} x={x} y={HIGH - high} width={WIDE} height={high} />
          </g>
        );
      })}
    </svg>
  );
}
