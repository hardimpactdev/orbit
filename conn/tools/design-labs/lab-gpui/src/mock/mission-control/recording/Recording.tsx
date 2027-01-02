// One recording of the fleet: a row for each thing Orbit measures, all on one time. A row says what it came to, draws
// when that was, and names what was behind it. Pointing at a moment draws one line through all of them, and every
// number becomes that moment's. Pointing at a name draws its part in every row that has it.
import { useEffect, useState, type FocusEvent, type KeyboardEvent, type PointerEvent, type ReactNode } from "react";
import { Change, StatisticText } from "../../Statistic";
import { Status, type PageProps, type Place } from "../shared";
import { bucketAt, Chart, lineAt, middleOf, useSize } from "./Chart";
import { PERIODS } from "./clock";
import type { History } from "./history";
import { momentOf, spokenOf, type Entry, type Pointed, type Second, type Track, type Words } from "./tracks";
import { clock, count as number, monthDay, percent, shortDay, weekday } from "./words";
import "./recording.css";

type Open = PageProps["open"];

/** The page's address with another place of Mission Control open. */
function hrefOf(to: Place) {
  const url = new URL(location.href);
  for (const key of ["item", "section", "sub", "file"] as const) {
    const value = key === "file" ? undefined : to[key];
    if (value) url.searchParams.set(key, value);
    else url.searchParams.delete(key);
  }
  if (to.view) url.searchParams.set("view", to.view);
  return url.href;
}
/** A link to a place. A click with a modifier opens it elsewhere, as any link does. */
export const linkTo = (to: Place, open: Open) => ({
  href: hrefOf(to),
  onClick: (event: { button: number; metaKey: boolean; ctrlKey: boolean; shiftKey: boolean; altKey: boolean; preventDefault: () => void }) => {
    if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    open(to);
  },
});

/** Where the axis has a word: at the start of a bucket, with a line through all rows. */
function ticksOf({ period, starts }: History, width: number) {
  const slot = width / starts.length;
  const hour = (time: number) => new Date(time).getUTCHours();
  const word = (time: number) => {
    if (period === "24h") return hour(time) === 0 ? shortDay(time) : hour(time) % (slot * 3 < 48 ? 6 : 3) === 0 ? clock(time) : undefined;
    if (period === "7d") return hour(time) === 0 ? (slot * 8 < 56 ? weekday(time) : shortDay(time)) : undefined;
    return new Date(time).getUTCDay() === 1 ? monthDay(time) : undefined;
  };
  return starts.flatMap((time, at) => {
    const words = word(time);
    return words ? [{ at, words, left: middleOf(at - 0.5, starts.length, width) }] : [];
  });
}

const SecondNumber = ({ second, at }: { second: Second; at: number | undefined }) => {
  const many = second.count(at);
  if (many === undefined) return null;
  return many ? (
    <span className="mcx-recording-second" data-tone={second.bad ? "bad" : undefined}>
      <b>{number(many)}</b> {second.words(many)}
    </span>
  ) : (
    <span>{second.none}</span>
  );
};

const TONES = { warning: "attention", bad: "failed", busy: "running" } as const;
const WordsUnder = ({ words: { text, change, tone } }: { words: Words }) => (
  <span className="mcx-recording-words">
    {tone ? <Status state={TONES[tone]}>{text}</Status> : text}
    {change && <small>{change}</small>}
  </span>
);

const NOTHING: Pointed = [];
/** What a name stands for: itself, and what it belongs to. */
export const keysOf = (entry: Entry | undefined): Pointed | undefined => entry && [entry.key, ...(entry.of ?? [])];

export function Names({
  entries,
  hues = {},
  pointed,
  onPoint,
  open,
  label,
  room = 0,
}: {
  entries: readonly Entry[];
  hues?: Readonly<Record<string, number>>;
  pointed?: Pointed | undefined;
  onPoint?: (entry: Entry | undefined) => void;
  open: Open;
  label: string;
  /** How many lines it keeps free for names that are not there yet. */
  room?: number;
}) {
  return (
    <ul className="mcx-recording-which" aria-label={label}>
      {Array.from({ length: room }, (_, index) => (
        <li key={index} className="mcx-recording-room" aria-hidden="true" />
      ))}
      {entries.map((entry) => {
        const name = (
          <>
            <span className="mcx-recording-name">{entry.name}</span>
            {entry.note && (
              <span className="mcx-recording-note" data-tone={entry.tone} data-firm={entry.firm}>
                {entry.note}
              </span>
            )}
            {entry.more && <span className="mcx-recording-note mcx-recording-more">{entry.more}</span>}
          </>
        );
        const whole = !entry.firm && (entry.fits ?? /\d/.test(entry.note ?? ""));
        const words = (
          <>
            {entry.drawn && <i className="mcx-recording-key" data-hue={hues[entry.key]} />}
            {whole ? <span className="mcx-recording-fits">{name}</span> : name}
            <span className="mcx-recording-value" data-standing={entry.standing}>
              {entry.value}
            </span>
          </>
        );
        const shared = {
          className: "mcx-recording-entry",
          "data-tip": entry.tip,
          "data-pointed": pointed?.some((key) => key === entry.key || entry.of?.includes(key)) || undefined,
          ...(onPoint && {
            onPointerEnter: () => onPoint(entry),
            onPointerLeave: () => onPoint(undefined),
            onFocus: () => onPoint(entry),
            onBlur: () => onPoint(undefined),
          }),
        };
        return (
          <li key={entry.key}>
            {entry.to ? (
              <a {...shared} {...linkTo(entry.to, open)}>
                {words}
              </a>
            ) : entry.run ? (
              <button type="button" aria-pressed={entry.pressed} {...shared} onClick={entry.run}>
                {words}
              </button>
            ) : (
              <span {...shared}>{words}</span>
            )}
          </li>
        );
      })}
    </ul>
  );
}

export function Recording({
  history,
  tracks,
  open,
  waiting,
  notes = {},
  marked = NOTHING,
  onPoint,
  lineTo,
  things = "the machines",
  long,
  chosen,
  onChoose,
}: {
  history: History;
  tracks: readonly Track[];
  open: Open;
  /** Nothing is loaded yet: the rows have their names and their places. */
  waiting?: boolean;
  /** What stands in a row in place of its chart: why it has none. */
  notes?: Readonly<Record<string, ReactNode>>;
  /** What is pointed at elsewhere on the page, and what is here. */
  marked?: Pointed;
  onPoint?: (keys: Pointed) => void;
  /** Where a line leads that is pointed at, on the page of what it stands for. */
  lineTo?: (key: string) => Place;
  /** What the lines are of, for the keys that go through them. */
  things?: string;
  /** Its names have what they belong to beside them, so they get more room in a wide page. */
  long?: boolean;
  /** The moment that is chosen: it stays when nothing else is pointed at. */
  chosen?: number | undefined;
  /** Makes a press on a moment choose it, and a second one let it go. */
  onChoose?: (at: number | undefined) => void;
}) {
  const [axis, { width }] = useSize<HTMLDivElement>();
  const [moment, setAt] = useState<number>();
  /** The name that is pointed at, and the machine whose line is. */
  const [named, setNamed] = useState<Entry>();
  const [line, setLine] = useState<string>();
  const here = keysOf(named) ?? (line ? [line] : NOTHING);
  const pointed = here.length ? here : marked;
  // Tells the page what is pointed at. A name and a line are left and entered in one move, so neither can tell alone
  useEffect(() => onPoint?.(here), [named, line]);
  const buckets = history.starts.length;
  const seen = moment ?? chosen;
  const at = seen === undefined || waiting ? undefined : Math.min(seen, buckets - 1);
  const choose = (next: number) => onChoose?.(next === chosen ? undefined : next);
  const measured = buckets - history.from;
  /** The machines that lead a row have a colour, the same one in all rows. There are two, and a third is the text's. */
  const lines = tracks.filter(({ form }) => form === "lines");
  /** On the page of one thing the names are of what is in it, and its line needs no colour. */
  const names = tracks.some(({ entries }) => entries);
  const drawn = new Set(lines.flatMap(({ parts }) => parts.flatMap(({ key, quiet }) => (quiet ? [] : [key]))));
  const inside = !names || (drawn.size === 1 && lines.some(({ parts }) => parts.length > 1));
  const leaders = new Set(inside ? [] : lines.flatMap(({ parts }) => (parts[0] ? [parts[0].key] : [])));
  const hues = Object.fromEntries([...leaders].sort().map((key, index) => [key, index + 1]));
  /** What the keys go through. */
  const machines = (lines[0]?.parts ?? []).filter(({ quiet }) => !inside || quiet);

  function follow(event: PointerEvent<HTMLDivElement>) {
    const cell = (event.target as Element).closest<HTMLElement>("[data-time]");
    if (!cell) return leave();
    const next = Math.max(history.from, bucketAt(event.clientX - axis.current!.getBoundingClientRect().left, buckets, width));
    setAt(next);
    const track = tracks.find(({ id, form }) => form === "lines" && id === cell.dataset.time);
    setLine(track && lineAt(track, next, event.clientY - cell.getBoundingClientRect().top, cell.clientHeight));
  }
  function leave() {
    setAt(undefined);
    setLine(undefined);
  }
  function step(event: KeyboardEvent) {
    const now = at ?? buckets - 1;
    const through = { ArrowUp: -1, ArrowDown: 1 }[event.key];
    if (through && machines.length) {
      event.preventDefault();
      const from = machines.findIndex(({ key }) => key === line);
      setLine(machines[from < 0 ? (through > 0 ? 0 : machines.length - 1) : (from + through + machines.length) % machines.length]!.key);
      setAt(now);
    }
    const next = { ArrowLeft: now - 1, ArrowRight: now + 1, Home: history.from, End: buckets - 1, PageUp: now - Math.round(buckets / 7), PageDown: now + Math.round(buckets / 7) }[event.key];
    if (event.key === "Escape") {
      leave();
      onChoose?.(undefined);
    }
    if (onChoose && !waiting && ["Enter", " "].includes(event.key)) {
      event.preventDefault();
      choose(now);
    }
    if (next === undefined) return;
    event.preventDefault();
    setAt(Math.max(history.from, Math.min(buckets - 1, next)));
  }
  /** All of a moment in words, and of the machine that the keys chose. */
  function spoken(index: number) {
    const all = tracks.map((track) => `${track.label} ${spokenOf(track, index)}`);
    const chosen = machines.find(({ key }) => key === line);
    const own = tracks.flatMap(({ id, form, parts }) => {
      const value = form === "lines" ? parts.find(({ key }) => key === chosen?.key)?.values[index] : undefined;
      return value === undefined ? [] : [`${id} ${percent(value)}`];
    });
    return [momentOf(history, index), ...all, ...(chosen ? [`${chosen.name}: ${own.join(", ") || "not measured"}`] : [])].map((sentence) => `${sentence}.`).join(" ");
  }
  const ticks = ticksOf(history, width);
  const middle = at === undefined ? 0 : middleOf(at, buckets, width);
  /** The starts of the days behind a chart, and the moment over it: cell after cell they make one line. */
  const times = (
    <span className="mcx-recording-times" aria-hidden="true">
      {ticks.map(({ at: index, left }) => index > 0 && <i key={index} style={{ left }} />)}
      {at !== undefined && <b style={{ left: middle }} />}
    </span>
  );

  return (
    <div
      className="mcx-recording"
      data-bare={!names || undefined}
      data-long={long}
      data-chooses={(onChoose && !waiting) || undefined}
      {...(onChoose &&
        !waiting && {
          onClick: (event: { target: EventTarget; clientX: number }) => {
            if ((event.target as Element).closest("[data-time]") && !(event.target as Element).closest("button, a"))
              choose(Math.max(history.from, bucketAt(event.clientX - axis.current!.getBoundingClientRect().left, buckets, width)));
          },
        })}
      onPointerMove={follow}
      onPointerDown={follow}
      // A finger that is lifted leaves its moment to be read, until it touches something else
      onPointerLeave={(event) => event.pointerType !== "touch" && leave()}
      onClickCapture={(event) => {
        const touched = (event.nativeEvent as globalThis.PointerEvent).pointerType === "touch";
        if (touched && (event.target as Element).closest("a[data-time]")) {
          event.preventDefault();
          event.stopPropagation();
        }
      }}
    >
      <div className="mcx-recording-axis" data-moment={at !== undefined || undefined}>
        <small>{!history.from && tracks.some(({ change }) => change) && `Against the ${PERIODS[history.period].span} before`}</small>
        <div
          ref={axis}
          data-time
          role="slider"
          tabIndex={waiting ? undefined : 0}
          aria-label="Moment"
          aria-description={`Left and right go through time${machines.length ? `, up and down through ${inside ? "what runs on it" : things}` : ""}${onChoose ? ", Enter shows a moment in the list" : ""}`}
          aria-orientation="horizontal"
          aria-valuemin={0}
          aria-valuemax={Math.max(0, measured - 1)}
          aria-valuenow={(at ?? buckets - 1) - history.from}
          aria-valuetext={at === undefined ? "The whole period" : spoken(at)}
          onKeyDown={step}
          onFocus={(event: FocusEvent<HTMLDivElement>) => event.currentTarget.matches(":focus-visible") && setAt(chosen ?? buckets - 1)}
          onBlur={leave}
        >
          {ticks.map(({ at: index, words, left }) => (
            <span key={index} style={{ left }} hidden={left > width - 40}>
              {words}
            </span>
          ))}
          {at !== undefined && (
            <output data-chosen={at === chosen || undefined} style={{ left: middle, ["--share" as string]: `${(-100 * middle) / width}%` }}>{momentOf(history, at)}</output>
          )}
        </div>
      </div>
      {tracks.map((track) => {
        const note = notes[track.id];
        const quiet = waiting || note !== undefined;
        const chart = <Chart track={track} at={at} pointed={pointed} hues={hues} {...(waiting && { still: true })} />;
        const target = (line && track.form === "lines" && lineTo?.(line)) || track.to;
        const what = (
          <>
            <StatisticText label={track.label} value={quiet ? "–" : track.value(at)}>
              {!quiet && at === undefined && track.change && <Change {...track.change} />}
              {!quiet && track.second && <SecondNumber second={track.second} at={at} />}
              {!quiet && track.whose && <span className="mcx-recording-whose">{track.whose(at)}</span>}
            </StatisticText>
            {/* While it loads they have their line already */}
            {waiting ? <WordsUnder words={{ text: "\u00a0" }} /> : !quiet && <WordsUnder words={track.words(at)} />}
          </>
        );
        return (
          <section key={track.id} className="mcx-recording-track" aria-label={track.label} data-form={track.form} data-track={track.id}>
            {track.to ? (
              <a className="statistic-cell mcx-recording-what" {...linkTo(track.to, open)}>
                {what}
                <span className="mcx-sr">Opens {track.page}</span>
              </a>
            ) : track.press && !quiet ? (
              <button type="button" className="statistic-cell mcx-recording-what" aria-pressed={track.press.pressed} data-tip={track.press.label} onClick={track.press.run}>
                {what}
                <span className="mcx-sr">{track.press.label}</span>
              </button>
            ) : (
              <div className="mcx-recording-what">{what}</div>
            )}
            {note !== undefined && !waiting ? (
              <div className="mcx-recording-when mcx-recording-missing" data-time>
                {times}
                {note}
              </div>
            ) : target ? (
              <a className="mcx-recording-when" data-time={track.id} tabIndex={-1} draggable={false} {...linkTo(target, open)}>
                {times}
                {chart}
              </a>
            ) : (
              <div className="mcx-recording-when" data-time={track.id}>
                {times}
                {chart}
              </div>
            )}
            {names && <Names {...(waiting && { room: track.entries?.().length ?? 0 })} entries={quiet ? [] : (track.entries?.(at, pointed) ?? [])} hues={hues} pointed={pointed} onPoint={setNamed} open={open} label={`${track.label}, by name`} />}
          </section>
        );
      })}
      {!waiting && <Values history={history} tracks={inside ? tracks : tracks.map((track) => ({ ...track, parts: track.parts.filter(({ quiet }) => !quiet) }))} />}
    </div>
  );
}

/** Every value of every chart, for who does not see them. */
function Values({ history, tracks }: { history: History; tracks: readonly Track[] }) {
  const machines = tracks.filter(({ form }) => form === "lines");
  return (
    <div className="mcx-sr mcx-recording-values">
      <table>
        <caption>Values over time</caption>
        <thead>
          <tr>
            <th scope="col">Time</th>
            {tracks.map((track) => (
              <th scope="col" key={track.id}>
                {track.label}
              </th>
            ))}
            {machines.flatMap((track) => track.parts.map((part) => <th scope="col" key={track.id + part.key}>{`${part.name}, ${track.id}`}</th>))}
          </tr>
        </thead>
        <tbody>
          {history.starts.map((time, at) =>
            at < history.from ? null : (
              <tr key={time}>
                <th scope="row">{momentOf(history, at)}</th>
                {tracks.map((track) => (
                  <td key={track.id}>{spokenOf(track, at)}</td>
                ))}
                {machines.flatMap((track) => track.parts.map((part) => <td key={track.id + part.key}>{part.values[at] === undefined ? "not measured" : track.peak(part.values[at])}</td>))}
              </tr>
            ),
          )}
        </tbody>
      </table>
    </div>
  );
}
