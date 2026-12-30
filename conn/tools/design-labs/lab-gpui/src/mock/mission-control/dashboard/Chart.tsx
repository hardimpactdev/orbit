// One track of the recording: columns for what happened, a line for how long, a line per machine for how full. All
// share the same time, so that one moment is the same number of pixels from the left in each.
import { useId, useLayoutEffect, useRef, useState } from "react";
import type { Track, Values } from "./tracks";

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
  const near = parts.flatMap(({ key, values }) => {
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
  /** The key of the name that is pointed at. */
  pointed: string | undefined;
  /** The machines with a colour of their own. */
  hues: Readonly<Record<string, number>>;
  /** Nothing is measured yet: only the place. */
  still?: boolean;
}) {
  const [box, { width, height }] = useSize<HTMLDivElement>();
  const fill = useId();
  const { values, form, parts, failed } = track;
  const buckets = values.length;
  const ground = height - INSET;
  const known = values.filter((value) => value !== undefined);
  const highest = Math.max(...known, 0);
  const top = track.top ?? (highest || 1);
  // A scale of its own starts at the ground and ends under the figure; a full machine reaches the cell's upper line
  const head = track.top ? INSET : HEAD;
  const y = (value: number) => ground - (value / top) * (ground - head);
  const x = (index: number) => middleOf(index, buckets, width);
  const slot = (width - 2 * INSET) / buckets;
  const thick = Math.max(1, Math.min(24, slot - GAP));
  const part = parts.find(({ key }) => key === pointed);
  const peakAt = values.lastIndexOf(highest);
  const side = x(peakAt) < 24 ? "start" : x(peakAt) > width - 24 ? "end" : undefined;

  const line = (points: readonly (readonly [number, number])[]) => {
    // At both ends it runs on to the cell's edge: a point is the middle of its bucket. How long something took was
    // measured in all of a bucket, so there a stretch is as wide as the columns over it, also one bucket alone
    const [first, last] = [points[0]!, points.at(-1)!];
    const own = form === "line";
    return [
      ...(first[0] === 0 || own ? [`${first[0] ? x(first[0]) - thick / 2 : INSET},${y(first[1])}`] : []),
      ...points.map(([index, value]) => `${x(index)},${y(value)}`),
      ...(last[0] === buckets - 1 || own ? [`${last[0] < buckets - 1 ? x(last[0]) + thick / 2 : width - INSET},${y(last[1])}`] : []),
    ];
  };
  /** A step of the line, with the same soft fill under it: a count belongs to all of its bucket. */
  const column = (index: number, value: number | undefined, kind: "all" | "failed" | "own") => {
    if (!value) return null;
    const over = Math.min(y(value), ground - 2);
    const place = { x: x(index) - thick / 2, y: over, width: thick };
    return (
      <g className="mcx-dashboard-column" data-kind={kind}>
        <rect {...place} height={ground - over} fill={kind === "all" ? `url(#${fill})` : undefined} />
        <rect {...place} height="1.5" />
      </g>
    );
  };
  const draw = (series: Values, name: string, props: Record<string, unknown> = {}, filled = false) =>
    stretches(series).map((points, index) => {
      const path = line(points);
      // One measurement alone has no length: a dot
      if (points.length === 1 && path.length === 1)
        return <circle key={`${name}${index}`} cx={x(points[0]![0])} cy={y(points[0]![1])} r="2.5" className="mcx-dashboard-dot" data-alone />;
      return (
        <g key={`${name}${index}`} {...props}>
          {filled && <polygon points={`${path[0]!.split(",")[0]},${ground} ${path.join(" ")} ${path.at(-1)!.split(",")[0]},${ground}`} fill={`url(#${fill})`} />}
          <polyline points={path.join(" ")} />
        </g>
      );
    });

  return (
    <div className="mcx-dashboard-chart" ref={box} role="img" aria-label={`${track.label}. ${track.summary}`} data-form={form}>
      {width > 0 && !still && (
        <svg width={width} height={height} aria-hidden="true" data-part={part ? true : undefined} data-many={parts.length > MANY || undefined}>
          <defs>
            <linearGradient id={fill} x1="0" y1={head} x2="0" y2={ground} gradientUnits="userSpaceOnUse">
              <stop stopColor="var(--chart)" stopOpacity={form === "columns" ? 0.3 : 0.22} />
              <stop offset="1" stopColor="var(--chart)" stopOpacity={form === "columns" ? 0.12 : 0} />
            </linearGradient>
          </defs>
          {form === "columns" &&
            values.map((value, index) => {
              if (!value) return null;
              return (
                <g key={index} data-at={index === at || undefined} data-running={index === buckets - 1 || undefined}>
                  {column(index, value, "all")}
                  {column(index, failed?.[index], "failed")}
                  {column(index, part?.values[index], "own")}
                </g>
              );
            })}
          {form === "line" && (
            <>
              {draw(values, "all", { className: "mcx-dashboard-line" }, true)}
              {part && draw(part.values, "part", { className: "mcx-dashboard-line", "data-own": true })}
            </>
          )}
          {form === "lines" &&
            [...parts].reverse().map((item, index, all) => (
              <g key={item.key} className="mcx-dashboard-line" data-hue={hues[item.key]} data-first={index === all.length - 1 || undefined} data-own={item.key === pointed || undefined}>
                {draw(item.values, item.key)}
              </g>
            ))}
          {track.marked && at === undefined && !part && highest > 0 && <circle cx={x(peakAt)} cy={y(highest)} r="2.5" className="mcx-dashboard-dot" data-alone data-hue={hues[parts[0]!.key]} />}
          {at !== undefined &&
            form !== "columns" &&
            (form === "line" ? [{ key: "all", values }, ...(part ? [part] : [])] : parts).map((item) => {
              const value = item.values[at];
              // Among many machines only those that can be told apart have a dot
              const plain = parts.length > MANY && !hues[item.key] && item.key !== pointed;
              return value === undefined || plain ? null : (
                <circle key={item.key} cx={x(at)} cy={y(value)} r="3.5" className="mcx-dashboard-dot" data-hue={hues[item.key]} data-own={item.key === pointed || undefined} />
              );
            })}
        </svg>
      )}
      {width > 0 && !still && form !== "lines" && highest > 0 && (
        <span className="mcx-dashboard-peak" aria-hidden="true" hidden={at !== undefined || !!part} data-side={side} style={{ left: x(peakAt), top: y(highest) }}>
          {track.peak(highest)}
        </span>
      )}
    </div>
  );
}
