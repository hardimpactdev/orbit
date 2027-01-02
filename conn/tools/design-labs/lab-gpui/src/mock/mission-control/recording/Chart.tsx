// One track of the recording: columns for what happened, a level for how many there are, a line per machine for how
// full. All share the same time, so that one moment is the same number of pixels from the left in each.
import { useId, useLayoutEffect, useRef, useState } from "react";
import type { Pointed, Track, Values } from "./tracks";

/** From the cell's left, right and lower line to what is drawn. */
const INSET = 4;
/** Over the highest value of a chart: room for its figure. */
const HEAD = 24;
const GAP = 2;
/** From more machines than this, those without a colour stand back. */
const MANY = 6;

export const middleOf = (at: number, buckets: number, width: number) => INSET + ((at + 0.5) * (width - 2 * INSET)) / buckets;
export const bucketAt = (x: number, buckets: number, width: number) =>
  Math.max(0, Math.min(buckets - 1, Math.floor(((x - INSET) / (width - 2 * INSET)) * buckets)));

/** How near the pointer has to be to a line, in pixels. */
const NEAR = 10;
/** The line of a full-scale chart that is nearest to a height in its cell. */
export function lineAt({ parts, top = 1 }: Track, at: number, height: number, cell: number) {
  const ground = cell - INSET;
  const near = parts.filter(({ quiet }) => !quiet).flatMap(({ key, values }) => {
    const value = values[at];
    return value === undefined ? [] : [{ key, away: Math.abs(ground - (value / top) * (ground - INSET) - height) }];
  });
  return near.filter(({ away }) => away <= NEAR).sort((a, b) => a.away - b.away)[0]?.key;
}

/** The size of what `ref` is on. */
export function useSize<T extends Element>() {
  const ref = useRef<T>(null);
  const [size, setSize] = useState({ width: 0, height: 0 });
  // Follows the element's size: what is drawn in it is measured in pixels
  useLayoutEffect(() => {
    const read = () => {
      const { width, height } = ref.current!.getBoundingClientRect();
      setSize((last) => (last.width === width && last.height === height ? last : { width, height }));
    };
    read();
    const observer = new ResizeObserver(read);
    observer.observe(ref.current!);
    return () => observer.disconnect();
  }, []);
  return [ref, size] as const;
}

/** The stretches of a line: it breaks where nothing was measured. */
function stretches(values: Values) {
  const found: (readonly [at: number, value: number])[][] = [];
  let open = false;
  values.forEach((value, at) => {
    if (value === undefined) {
      open = false;
      return;
    }
    if (!open) found.push([]);
    open = true;
    found.at(-1)!.push([at, value]);
  });
  return found;
}

export function Chart({
  track,
  at,
  pointed,
  hues,
  still,
}: {
  track: Track;
  at: number | undefined;
  /** The keys of what is pointed at. */
  pointed: Pointed;
  /** The machines with a colour of their own. */
  hues: Readonly<Record<string, number>>;
  /** Nothing is measured yet: only the place. */
  still?: boolean;
}) {
  const [box, { width, height }] = useSize<HTMLDivElement>();
  const fill = useId();
  const { values, form, parts, bad } = track;
  const buckets = values.length;
  const ground = height - INSET;
  const known = values.filter((value) => value !== undefined);
  const highest = Math.max(...known, 0);
  const top = track.top ?? (Math.max(highest, track.least ?? 0) || 1);
  // A scale of its own starts at the ground and ends under the figure; a full machine reaches the cell's upper line
  const head = track.top ? INSET : HEAD;
  /** From the ground to the top of the scale, 0 to 1. With named heights every tenfold is as long, else twice as high is twice as much. */
  const share = (value: number) => (track.scale ? Math.log(Math.max(1, value)) / Math.log(Math.max(10, top)) : value / top);
  const y = (value: number) => ground - share(value) * (ground - head);
  const x = (index: number) => middleOf(index, buckets, width);
  const slot = (width - 2 * INSET) / buckets;
  const thick = Math.max(1, Math.min(24, slot - GAP));
  const part = parts.find(({ key }) => pointed.includes(key));
  const drawn = parts.filter((item) => !item.quiet || item === part);
  const peakAt = values.lastIndexOf(highest);
  const side = x(peakAt) < 24 ? "start" : x(peakAt) > width - 24 ? "end" : undefined;

  const line = (points: readonly (readonly [number, number])[]) => {
    // At both ends it runs on to the cell's edge: a point is the middle of its bucket
    const [first, last] = [points[0]!, points.at(-1)!];
    return [
      ...(first[0] === 0 ? [`${INSET},${y(first[1])}`] : []),
      ...points.map(([index, value]) => `${x(index)},${y(value)}`),
      ...(last[0] === buckets - 1 ? [`${width - INSET},${y(last[1])}`] : []),
    ];
  };
  /** A step of the line, with the same soft fill under it: a count belongs to all of its bucket. */
  const column = (index: number, value: number | undefined, kind: "all" | "bad" | "own") => {
    if (!value) return null;
    const over = Math.min(y(value), ground - 2);
    const place = { x: x(index) - thick / 2, y: over, width: thick };
    return (
      <g className="mcx-recording-column" data-kind={kind}>
        <rect {...place} height={ground - over} fill={kind === "all" ? `url(#${fill})` : undefined} />
        <rect {...place} height="1.5" />
      </g>
    );
  };
  /** A column as high as what the slowest take, and a light line in it at what is usual. Of one alone both are the same. */
  const range = (index: number, low: number | undefined, high: number | undefined, kind: "all" | "own") => {
    if (low === undefined || high === undefined) return null;
    const over = Math.min(y(high), ground - 2);
    const usual = Math.min(Math.max(y(low), over), ground - 1.5);
    const place = { x: x(index) - thick / 2, width: thick };
    return (
      <g className="mcx-recording-column mcx-recording-range" data-kind={kind}>
        <rect {...place} y={over} height={ground - over} fill={kind === "all" ? `url(#${fill})` : undefined} />
        {/* Nearer than this the two would be one thick line */}
        {usual - over >= 3 && <rect {...place} y={over} height="1.5" />}
        <rect {...place} y={usual - over < 3 ? over : usual} height="1.5" />
      </g>
    );
  };
  /** How many there are holds for all of a bucket, and goes on into the next: steps without a gap between them. */
  const level = (series: Values, kind: "all" | "bad" | "own") =>
    stretches(kind === "all" ? series : series.map((value) => value || undefined)).map((points, index) => {
      const top = (value: number) => Math.min(y(value), ground - (kind === "all" ? 2 : 3));
      const steps = points.flatMap(([at, value]) => [`${INSET + at * slot},${top(value)}`, `${INSET + (at + 1) * slot},${top(value)}`]);
      const [from, to] = [INSET + points[0]![0] * slot, INSET + (points.at(-1)![0] + 1) * slot];
      return (
        <g key={`${kind}${index}`} className="mcx-recording-level" data-kind={kind}>
          <polygon points={`${from},${ground} ${steps.join(" ")} ${to},${ground}`} fill={kind === "all" ? `url(#${fill})` : undefined} />
          <polyline points={steps.join(" ")} />
        </g>
      );
    });
  const draw = (series: Values, name: string) =>
    stretches(series).map((points, index) => {
      const path = line(points);
      // One measurement alone has no length: a dot
      if (points.length === 1 && path.length === 1)
        return <circle key={`${name}${index}`} cx={x(points[0]![0])} cy={y(points[0]![1])} r="2.5" className="mcx-recording-dot" data-alone />;
      return (
        <polyline key={`${name}${index}`} points={path.join(" ")} />
      );
    });

  return (
    <div className="mcx-recording-chart" ref={box} role="img" aria-label={`${track.label}. ${track.summary}`} data-form={form}>
      {width > 0 && !still && (
        <svg width={width} height={height} aria-hidden="true" data-part={part ? true : undefined} data-many={drawn.length > MANY || undefined}>
          <defs>
            <linearGradient id={fill} x1="0" y1={head} x2="0" y2={ground} gradientUnits="userSpaceOnUse">
              <stop stopColor="var(--chart)" stopOpacity={form === "level" ? 0.22 : 0.3} />
              <stop offset="1" stopColor="var(--chart)" stopOpacity={form === "level" ? 0.02 : 0.12} />
            </linearGradient>
          </defs>
          {form === "columns" &&
            values.map((value, index) => {
              if (!value) return null;
              return (
                <g key={index} data-at={index === at || undefined} data-running={index === buckets - 1 || undefined}>
                  {column(index, value, "all")}
                  {column(index, bad?.[index], "bad")}
                  {column(index, part?.values[index], "own")}
                </g>
              );
            })}
          {form === "range" && (
            <>
              {track.scale?.map(({ value }) => <line key={value} className="mcx-recording-scale" x1={INSET} x2={width - INSET} y1={Math.round(y(value)) - 0.5} y2={Math.round(y(value)) - 0.5} />)}
              {values.map((value, index) => (
                <g key={index} data-at={index === at || undefined} data-running={index === buckets - 1 || undefined}>
                  {range(index, track.low?.[index], value, "all")}
                  {range(index, part?.low?.[index], part?.values[index], "own")}
                </g>
              ))}
            </>
          )}
          {form === "level" && (
            <>
              {level(values, "all")}
              {part && level(part.values, "own")}
              {bad && level(bad, "bad")}
            </>
          )}
          {form === "lines" &&
            [...drawn].reverse().map((item, index, all) => (
              <g key={item.key} className="mcx-recording-line" data-hue={hues[item.key]} data-first={index === all.length - 1 || undefined} data-own={item === part || undefined}>
                {draw(item.values, item.key)}
              </g>
            ))}
          {track.marked && at === undefined && !part && highest > 0 && <circle cx={x(peakAt)} cy={y(highest)} r="2.5" className="mcx-recording-dot" data-alone data-hue={hues[parts[0]!.key]} />}
          {at !== undefined &&
            form !== "columns" &&
            form !== "range" &&
            (form === "level" ? [{ key: "all", name: "all", values }] : drawn).map((item) => {
              const value = item.values[at];
              // Among many machines only those that can be told apart have a dot
              const plain = drawn.length > MANY && !hues[item.key] && item !== part;
              return value === undefined || plain ? null : (
                <circle key={item.key} cx={x(at)} cy={y(value)} r="3.5" className="mcx-recording-dot" data-hue={hues[item.key]} data-own={item === part || undefined} />
              );
            })}
        </svg>
      )}
      {width > 0 &&
        !still &&
        // Of names that would stand on each other the lower one goes
        track.scale?.filter(({ value }, index, all) => index === all.length - 1 || y(value) - y(all[index + 1]!.value) >= 14).map(({ value, words }) => (
          <span key={value} className="mcx-recording-scale-name" aria-hidden="true" style={{ top: y(value) }}>
            {words}
          </span>
        ))}
      {width > 0 && !still && (form !== "lines" || !track.top) && highest > 0 && (
        <span className="mcx-recording-peak" aria-hidden="true" hidden={at !== undefined || !!part} data-side={side} style={{ left: x(peakAt), top: y(highest) }}>
          {track.peak(highest)}
        </span>
      )}
    </div>
  );
}
