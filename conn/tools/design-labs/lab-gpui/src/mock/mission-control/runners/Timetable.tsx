// Time as lines of bars: a line for each runner, a bar for each job, and now at the right edge. Pointing at a moment
// draws one line through all of them, and what stands at their ends becomes that moment's. Pointing at a job lights up
// all that was started with it, on whatever machine.
import { memo, useRef, useState, type FocusEvent, type KeyboardEvent, type PointerEvent, type ReactNode } from "react";
import { useSize } from "../recording/Chart";
import { linkTo } from "../recording/Recording";
import type { PageProps, Place } from "../shared";
import { isSlow } from "./reading";
import type { Job } from "./schedule";

export interface Bar {
  readonly job: Job;
  readonly from: number;
  /** None while it goes on. */
  readonly to?: number;
  /** In a stack its line, from the ground up. */
  readonly row?: number;
  readonly waits?: "its turn" | "in vain";
}
export interface Line {
  readonly id: string;
  /** One bar after another, or as many over each other as there were at once. */
  readonly form: "line" | "stack";
  /** The time at its left edge. */
  readonly from: number;
  readonly bars: readonly Bar[];
  /** When it was there: a thin line through the time that it was connected. */
  readonly there?: readonly (readonly [from: number, to: number])[];
  /** What it is, and where that leads or what it does. */
  readonly what: ReactNode;
  readonly to?: Place | undefined;
  readonly run?: { readonly on: boolean; readonly press: () => void };
  /** What it does at a moment, or now. */
  readonly which: (at: number | undefined, job: Job | undefined) => ReactNode;
  /** All of it in a sentence. */
  readonly summary: string;
  /** A group's first line. */
  readonly head?: boolean;
  /** How many lines of words it always has room for at its end. */
  readonly room?: number;
}
export interface Tick {
  /** From 0, the left edge, to 1. */
  readonly at: number;
  readonly words: string;
}

/** Over and under what is stacked. */
const ROOM = 7;
const THICK = 12;
const LEAST = 1.5;
/** How near the pointer has to be to a bar, in pixels. */
const NEAR = 4;

interface Drawn {
  readonly bar: Bar;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}
/** Where the bars of a line are, in pixels. */
function placed({ bars, form, from }: Line, span: number, known: number, width: number, height: number): readonly Drawn[] {
  const end = Math.min(known, from + span);
  const shown = bars.filter((bar) => bar.from < end && (bar.to ?? Infinity) > from);
  const rows = Math.max(1, ...shown.map(({ row = 0 }) => row + 1));
  const unit = Math.max(1.5, Math.min(5, (height - 2 * ROOM) / rows));
  return shown.map((bar) => {
    const [start, stop] = [Math.max(bar.from, from), Math.min(bar.to ?? end, end)].map((time) => ((time - from) / span) * width) as [number, number];
    // A pixel stays free before the next one
    const wide = Math.max(LEAST, stop - start - (bar.to === undefined || bar.to > end || stop - start < 4 ? 0 : 1));
    const x = Math.min(start, width - wide);
    if (form === "line") return { bar, x, y: (height - THICK) / 2, width: wide, height: THICK };
    return { bar, x, y: height - ROOM - (bar.row! + 1) * unit, width: wide, height: Math.max(1, unit - 1) };
  });
}
const cut = (value: number) => Math.round(value * 10) / 10;
const shape = ({ x, y, width, height }: Drawn) => `M${cut(x)} ${cut(y)}h${cut(width)}v${cut(height)}h${cut(-width)}z`;
/** Rounded where there is something to round, and straight where it goes on. */
function rounded({ x, y, width, height }: Drawn, on: boolean) {
  const r = Math.min(2, width / 2, height / 2);
  const right = x + width;
  return `M${cut(x + r)} ${y}H${cut(on ? right : right - r)}${on ? `V${y + height}` : `q${r} 0 ${r} ${r}V${y + height - r}q0 ${r} ${-r} ${r}`}H${cut(x + r)}q${-r} 0 ${-r} ${-r}V${y + r}q0 ${-r} ${r} ${-r}z`;
}
type Tone = "done" | "failed" | "runs" | "waited" | "waits" | "vain";
function toneOf({ job, to = Infinity, waits }: Bar, known: number): Tone {
  if (waits) return to <= known ? "waited" : waits === "in vain" ? "vain" : "waits";
  return to > known ? "runs" : job.result === "failure" ? "failed" : "done";
}
/** What asks for a look is drawn last, over the rest. */
const TONES: readonly Tone[] = ["waited", "done", "waits", "runs", "vain", "failed"];

const Bars = memo(function Bars({ drawn, line, known, span, width }: { drawn: readonly Drawn[]; line: Line; known: number; span: number; width: number }) {
  return TONES.map((tone) => {
    const own = drawn.filter(({ bar }) => toneOf(bar, known) === tone);
    if (!own.length) return null;
    return (
      <g key={tone}>
        <path className="mcx-runners-bar" data-tone={tone} d={own.map((item) => (line.form === "line" ? rounded(item, tone === "runs") : shape(item))).join("")} />
        {/* What it takes longer than as a rule */}
        {tone === "runs" &&
          own
            .filter(({ bar }) => isSlow(bar.job, known))
            .map((item) => {
              const x = Math.max(item.x, ((item.bar.from + item.bar.job.usual - line.from) / span) * width);
              return <path key={item.bar.job.id} className="mcx-runners-bar" data-tone="slow" d={shape({ ...item, x, width: item.x + item.width - x })} />;
            })}
      </g>
    );
  });
});

function Track({ line, span, known, width, lit }: { line: Line; span: number; known: number; width: number; lit: ((job: Job) => boolean) | undefined }) {
  const [box, { height }] = useSize<HTMLDivElement>();
  const x = (time: number) => Math.max(0, Math.min(width, ((time - line.from) / span) * width));
  const drawn = placed(line, span, known, width, height);
  const shared = { line, known, span, width };
  return (
    <div className="mcx-runners-track" ref={box} role="img" aria-label={line.summary}>
      {width > 0 && height > 0 && (
        <svg width={width} height={height} aria-hidden="true">
          {line.there?.map(([from, to]) => (
            <path key={from} className="mcx-runners-there" d={`M${x(from)} ${height / 2}H${x(to)}`} />
          ))}
          <g opacity={lit ? 0.28 : undefined}>
            <Bars drawn={drawn} {...shared} />
          </g>
          {lit && <Bars drawn={drawn.filter(({ bar }) => lit(bar.job))} {...shared} />}
        </svg>
      )}
    </div>
  );
}

/** A place between the left edge, 0, and the right one, 1. */
const within = (at: number) => Math.max(0, Math.min(1, at));
interface Pointed {
  /** From 0, the left edge, to 1. */
  readonly at: number;
  readonly line?: string | undefined;
  readonly job?: Job | undefined;
}

export function Timetable({
  label,
  lines,
  span,
  known,
  now = known,
  since,
  ticks,
  nameOf,
  what,
  which,
  then = "Then",
  lit,
  onPoint,
  say,
  tell,
  leads,
  open,
  quiet,
}: {
  label: string;
  lines: readonly Line[];
  /** How much time a line has from its left edge to its right one. */
  span: number;
  /** Until when it was read: what comes after that is left open. */
  known: number;
  now?: number;
  /** From when on there is something to know. */
  since?: number;
  ticks: readonly Tick[];
  /** A moment in words. */
  nameOf: (time: number) => string;
  /** The headings of the first and of the last column. */
  what: ReactNode;
  which: ReactNode;
  /** The last one's while a moment is pointed at. */
  then?: string;
  /** What is pointed at elsewhere on the page. */
  lit?: ((job: Job) => boolean) | undefined;
  onPoint?: (job: Job | undefined) => void;
  /** A job in a sentence, and where it leads. */
  say: (job: Job) => string;
  /** All of a moment in a sentence. */
  tell?: (at: number) => string;
  leads: (job: Job) => Place;
  open: PageProps["open"];
  /** Nothing is loaded yet: only the places. */
  quiet?: boolean;
}) {
  const [axis, { width }] = useSize<HTMLDivElement>();
  const [pointed, setPointed] = useState<Pointed>();
  const one = pointed?.line ? lines.find(({ id }) => id === pointed.line) : undefined;
  const job = pointed?.job;
  const from = (one ?? lines[0])?.from ?? 0;
  const time = pointed && Math.min(known, from + pointed.at * span);
  const own = job && ((other: Job) => other.run === job.run);
  const left = pointed ? (width * (time! - from)) / span : 0;

  /** Whether a finger is on the job that it pointed at before: the first touch shows, the second one opens. */
  const again = useRef(false);

  function point(next: Pointed | undefined) {
    setPointed(next);
    if (next?.job !== job) onPoint?.(next?.job);
  }
  function follow(event: PointerEvent<HTMLDivElement>) {
    const row = (event.target as Element).closest<HTMLElement>("[data-line]");
    const track = (event.target as Element).closest<HTMLElement>("[data-time]");
    if (!track || quiet) return point(undefined);
    const box = axis.current!.getBoundingClientRect();
    const x = event.clientX - box.left;
    const at = within(x / width);
    const line = lines.find(({ id }) => id === row?.dataset.line);
    if (!line) return point({ at });
    const y = event.clientY - track.getBoundingClientRect().top;
    const near = placed(line, span, known, width, track.clientHeight)
      .map((item) => ({ item, away: Math.hypot(Math.max(0, item.x - x, x - item.x - item.width), line.form === "line" ? 0 : Math.max(0, item.y - y, y - item.y - item.height)) }))
      .filter(({ away }) => away <= NEAR)
      .sort((a, b) => a.away - b.away)[0]?.item;
    if (event.type === "pointerdown") again.current = !!near && near.bar.job === job;
    point({ at, line: line.id, job: near?.bar.job });
  }
  /** Left and right go through time, or from job to job on the line that up and down have chosen. */
  function step(event: KeyboardEvent) {
    const reach = (line: Line, next: { start: number; job: Job }) => point({ at: within((next.start - line.from) / span), line: line.id, job: next.job });
    const jobsOf = (line: Line) => line.bars.filter((bar) => bar.from < Math.min(known, line.from + span) && (bar.to ?? Infinity) > line.from).map((bar) => ({ start: bar.from, job: bar.job })).sort((a, b) => a.start - b.start);
    const at = pointed?.at ?? 1;
    if (event.key === "Escape") return point(undefined);
    if (event.key === "Enter" && job) return open(leads(job));
    const down = { ArrowUp: -1, ArrowDown: 1 }[event.key];
    if (down) {
      event.preventDefault();
      const index = lines.findIndex(({ id }) => id === pointed?.line);
      const next = lines[index < 0 ? (down > 0 ? 0 : lines.length - 1) : (index + down + lines.length) % lines.length]!;
      const last = jobsOf(next).findLast(({ start }) => start <= next.from + at * span);
      return last ? reach(next, last) : point({ at, line: next.id });
    }
    const through = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (through && one) {
      event.preventDefault();
      const jobs = jobsOf(one);
      const index = jobs.findIndex((entry) => entry.job === job);
      const next = index < 0 ? (through < 0 ? jobs.at(-1) : undefined) : jobs[index + through];
      return next && reach(one, next);
    }
    const next = { ArrowLeft: at - 1 / 72, ArrowRight: at + 1 / 72, PageUp: at - 1 / 6, PageDown: at + 1 / 6, Home: 0, End: 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    point({ at: within(next) });
  }
  const spoken = () => `${nameOf(time!)}. ${job ? `${say(job)}.` : (one?.summary ?? tell?.(time!) ?? "")}`;
  const gaps = lines[0] && [
    ...(since !== undefined && since > lines[0].from ? [{ key: "before", left: 0, right: (since - lines[0].from) / span, words: "Not known" }] : []),
    ...(known < now ? [{ key: "after", left: (known - lines[0].from) / span, right: 1, words: "Not read" }] : []),
  ];

  return (
    <section
      className="mcx-runners-time"
      aria-label={label}
      onPointerMove={follow}
      onPointerDown={follow}
      // A finger that is lifted leaves its moment to be read
      onPointerLeave={(event) => event.pointerType !== "touch" && point(undefined)}
      onClick={(event) => {
        const shows = (event.nativeEvent as globalThis.PointerEvent).pointerType === "touch" && !again.current;
        if (job && !shows && (event.target as Element).closest("[data-time]")) open(leads(job));
      }}
      data-job={!!job || undefined}
    >
      <div className="mcx-runners-head" data-moment={!!pointed || undefined}>
        <span className="mcx-runners-what">{what}</span>
        <div
          ref={axis}
          className="mcx-runners-axis"
          data-time
          role="slider"
          tabIndex={quiet ? undefined : 0}
          aria-label="Moment"
          aria-description="Left and right go through time, up and down through the lines, and then left and right from job to job"
          aria-orientation="horizontal"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={Math.round((pointed?.at ?? 1) * 100)}
          aria-valuetext={pointed ? spoken() : "Now"}
          onKeyDown={step}
          onFocus={(event: FocusEvent<HTMLDivElement>) => event.currentTarget.matches(":focus-visible") && point({ at: 1 })}
          onBlur={() => point(undefined)}
        >
          {ticks.map(({ at, words }) => (
            <span key={at} style={{ left: at * width }} hidden={at * width > width - 34}>
              {words}
            </span>
          ))}
          {pointed && <output style={{ left, ["--share" as string]: `${(-100 * left) / width}%` }}>{nameOf(time!)}</output>}
        </div>
        <span className="mcx-runners-which">{pointed ? then : which}</span>
      </div>
      <div className="mcx-runners-lines">
        <div className="mcx-runners-over" aria-hidden="true">
          {ticks.map(({ at }) => at > 0 && <i key={at} style={{ left: at * width }} />)}
          {gaps?.map(({ key, left: start, right, words }) => (
            <span key={key} className="mcx-runners-gap" style={{ left: start * width, width: (right - start) * width }}>
              {(right - start) * width > 80 && <em>{words}</em>}
            </span>
          ))}
        </div>
        {lines.map((line) => (
          <div key={line.id} className="mcx-runners-line" data-line={line.id} data-form={line.form} data-head={line.head} style={line.room ? { ["--room" as string]: line.room } : undefined} data-on={line === one || undefined} data-bare={!!line.run || undefined}>
            {line.to ? (
              <a className="mcx-runners-what" {...linkTo(line.to, open)}>
                {line.what}
              </a>
            ) : line.run ? (
              <button type="button" className="mcx-runners-what" aria-expanded={line.run.on} onClick={line.run.press}>
                {line.what}
              </button>
            ) : (
              <div className="mcx-runners-what">{line.what}</div>
            )}
            <div className="mcx-runners-when" data-time>
              {!quiet && <Track line={line} span={span} known={known} width={width} lit={own ?? lit} />}
            </div>
            <div className="mcx-runners-which">{!quiet && line.which(pointed && Math.min(known, line.from + pointed.at * span), line === one ? job : undefined)}</div>
          </div>
        ))}
        {pointed && (
          <div className="mcx-runners-over" aria-hidden="true">
            <b style={{ left }} />
          </div>
        )}
      </div>
    </section>
  );
}
