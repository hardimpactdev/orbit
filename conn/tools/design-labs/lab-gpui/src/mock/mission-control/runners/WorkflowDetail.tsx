// A workflow's page: its last runs side by side, how long each took and which failed, and the same runs as a list.
import { useState } from "react";
import { useSize } from "../recording/Chart";
import { linkTo } from "../recording/Recording";
import { moment, when } from "../recording/words";
import { StatisticText } from "../../Statistic";
import { Card, Cards, Detail, DetailNotice, PropertyLink, Status, type PageProps } from "../shared";
import { RunList } from "./Lists";
import { isRunning, keepsFailing, LATEST, tookOf, type Known, type Pass, type WorkflowRecord } from "./reading";
import { about, changeOf, placeOf, titleOf } from "./words";

/** The latest runs as columns, as high as they took long, against what is usual. */
function Passes({ record: { passes, usual, failed, over }, now, open }: { record: WorkflowRecord; now: number; open: PageProps["open"] }) {
  const [box, { width, height }] = useSize<HTMLDivElement>();
  const [at, setAt] = useState<number>();
  const shown = Math.min(at ?? passes.length - 1, passes.length - 1);
  const pass = passes[shown]!;
  const took = (entry: Pass) => tookOf(entry, now) ?? 0;
  const top = Math.max(1, ...passes.map(took), (usual ?? 0) * 1.25);
  const [head, foot] = [14, 4];
  const y = (value: number) => height - foot - (value / top) * (height - head - foot);
  const slot = width / LATEST;
  const go = (next: number) => setAt(Math.max(0, Math.min(passes.length - 1, next)));
  const state = pass.failed ? "failed" : pass.ended === undefined ? "running" : undefined;
  const said = pass.started === undefined ? "Waits" : `${pass.failed ? "Failed after" : pass.ended === undefined ? "Runs for" : "Took"} ${about(took(pass))}`;
  return (
    <div className="mcx-runners-passes" role="group" aria-label={`Last ${LATEST} runs`}>
      <div className="mcx-recording-what">
        <StatisticText label={`Last ${LATEST} runs`} value={usual === undefined ? "–" : about(usual)}>
          {usual !== undefined && <span>usually</span>}
        </StatisticText>
        <span className="mcx-recording-words">{over ? `${failed || "None"} of ${over} failed` : "None is over yet"}</span>
      </div>
      <div
        ref={box}
        className="mcx-runners-columns"
        role="slider"
        tabIndex={0}
        aria-label="Run"
        aria-valuemin={1}
        aria-valuemax={passes.length}
        aria-valuenow={shown + 1}
        aria-valuetext={`${titleOf(pass.run)}, ${said}, ${when(pass.run.at, now)}`}
        onKeyDown={(event) => {
          if (event.key === "Enter") return open(placeOf(pass.run, pass.jobs[0]!.workflow.id));
          const next = { ArrowLeft: shown - 1, ArrowRight: shown + 1, Home: 0, End: passes.length - 1 }[event.key];
          if (event.key === "Escape") setAt(undefined);
          if (next === undefined) return;
          event.preventDefault();
          go(next);
        }}
        onPointerMove={(event) => go(Math.floor((event.clientX - event.currentTarget.getBoundingClientRect().left) / slot) - (LATEST - passes.length))}
        onPointerLeave={(event) => event.pointerType !== "touch" && setAt(undefined)}
        onBlur={() => setAt(undefined)}
      >
        {width > 0 && (
          <svg width={width} height={height} aria-hidden="true">
            {passes.map((entry, index) => {
              const high = Math.max(2, height - foot - y(took(entry)));
              return <rect key={entry.run.id} className="mcx-runners-bar" data-tone={entry.failed ? "failed" : entry.ended === undefined ? "runs" : "done"} data-back={(at !== undefined && index !== shown) || undefined} x={(LATEST - passes.length + index) * slot + 1} y={height - foot - high} width={Math.max(2, Math.min(40, slot - 2))} height={high} />;
            })}
            {usual !== undefined && <path className="mcx-runners-usual" d={`M0 ${Math.round(y(usual)) + 0.5}H${width}`} />}
          </svg>
        )}
      </div>
      <a className="mcx-runners-pass" {...linkTo(placeOf(pass.run, pass.jobs[0]!.workflow.id), open)}>
        <span>{titleOf(pass.run)}</span>
        <Status {...(state && { state })}>{said}</Status>
        <small>
          {changeOf(pass.run) === "—" ? "" : `${changeOf(pass.run)} · `}
          {moment(pass.run.at, now)}
        </small>
      </a>
    </div>
  );
}

export function WorkflowDetail({ record, known: all, open }: { record: WorkflowRecord; known: Known; open: PageProps["open"] }) {
  const { workflow, passes, streak } = record;
  const { known } = all;
  const over = passes.filter(({ ended }) => ended !== undefined);
  const [first, well] = [over.at(-streak), over.findLast(({ failed }) => !failed)];
  return (
    <Detail
      list="Runners"
      current={`${workflow.project} ${workflow.name}`}
      onBack={() => open({ section: "workflows" })}
      title={workflow.name}
      facts={
        <>
          {keepsFailing(record) ? <Status state="failed">Last {streak} failed</Status> : passes.some(({ jobs }) => jobs.some((job) => isRunning(job, known))) ? <Status state="running">Running</Status> : "Idle"}
          <PropertyLink onClick={() => open({ view: "projects", item: workflow.project })}>{workflow.project}</PropertyLink>
        </>
      }
      notices={
        keepsFailing(record) &&
        first && (
          <DetailNotice tone="error" lead={`Fails since ${when(first.run.at, known)}.`}>
            {well && `The last run that went well: ${titleOf(well.run)}, ${changeOf(well.run)}, ${when(well.run.at, known)}.`}
          </DetailNotice>
        )
      }
    >
      <Passes record={record} now={known} open={open} />
      <Cards>
        <Card title="Latest runs" count={passes.length}>
          <RunList record={record} known={all} open={open} />
        </Card>
      </Cards>
    </Detail>
  );
}
