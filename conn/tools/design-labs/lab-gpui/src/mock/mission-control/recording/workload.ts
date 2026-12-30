// The rows of what runs on a machine: how much of its processor and memory an instance or a process took.
import type { InstanceRecord } from "../instances/fixture";
import { NODE_RECORDS } from "../nodes/fixture";
import { awayReason, PROCESSES, type Process } from "../processes/fixture";
import { INSTANCES } from "../shared";
import { hash, HOURS, startOf, spanOf } from "./clock";
import { highest, hourOfDay, measuring, wave, type History, type Hourly } from "./history";
import { hourlyOf, processesOf, sizeOf, type Used } from "./node";
import { NOW } from "./outlook";
import { partsOf, type Taker } from "./parts";
import type { Track } from "./tracks";
import { percent, start, when } from "./words";

/** The hour of a period in which it stood highest. */
function peakOf({ period, hours }: History, hourly: Hourly) {
  const values = Array.from({ length: Math.min(spanOf(period).end, hours) }, (_, back) => hourly(back) ?? 0);
  return values.indexOf(Math.max(...values));
}
const since = (history: History, hourly: Hourly, total: number | undefined) => (at?: number) => ({
  text: at !== undefined ? "" : total === undefined ? "Not measured" : start(when(startOf(peakOf(history, hourly)), NOW)),
});

/** Of an instance: the same share of its node that it has on the node's page, and which of its processes took it. */
export function tracksOfInstance(history: History, { id, nodeId }: InstanceRecord): readonly Track[] {
  const node = NODE_RECORDS.get().find((record) => record.id === nodeId);
  const rows = (["cpu", "memory"] as const).map((key): Track | undefined => {
    const hourly = hourlyOf(history, id, key);
    if (!hourly || !node?.metrics) return undefined;
    const whole = measuring(history.period, history.hours)(id, hourly, highest);
    const all = key === "cpu" ? node.metrics.cores.length : node.metrics.memory[1];
    /** What its processes take now, as a part of the node. */
    const own = processesOf("instance", id, key) / all;
    const takers: readonly Taker[] = [
      ...PROCESSES.filter(({ owner }) => owner.type === "instance" && owner.id === id).map(
        (process): Taker => ({
          key: `process:${process.id}`,
          name: process.name,
          to: { view: "processes", item: process.id },
          weight: () => ((key === "cpu" ? process.cpu : (process.memory ?? 0) / 1024 ** 3) ?? 0) / all + 0.0004,
        }),
      ),
      { key: "own", name: "Its other programs", tip: "Requests, agents, tests and builds", weight: (back) => Math.max(0.004, (hourly(back) ?? 0) - own) },
    ];
    const { parts, entries } = partsOf(history, { whole, hourly, top: peakOf(history, hourly) }, takers);
    const label = key === "cpu" ? "CPU" : "Memory";
    const size = key === "cpu" ? `of ${all} cores` : `of ${sizeOf(all)}`;
    return {
      id: key,
      label,
      page: "Instances",
      value: (at) => ((at === undefined ? whole.total : whole.values[at]) === undefined ? "–" : percent((at === undefined ? whole.total : whole.values[at])!)),
      whose: () => size,
      words: since(history, hourly, whole.total),
      form: "lines",
      values: whole.values,
      parts: [{ key: `instance:${id}`, name: id, values: whole.values }, ...parts],
      top: 1,
      marked: true,
      peak: percent,
      entries,
      summary: `${label}: at most ${percent(whole.total ?? 0)} ${size} of ${node.name}. ${entries().map(({ name, value }) => `${name} ${value}`).join(", ")}.`,
    };
  });
  return rows.flatMap((row) => row ?? []);
}

/** What a process took, hour by hour, up to what its page says now. One that stopped has none since. */
function hourlyOfProcess(process: Process, key: Used): Hourly {
  const seed = [...process.id].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 9973, 7);
  const now = process[key];
  const like = PROCESSES.find((other) => other.name === process.name && other[key]);
  const usual = now ?? like?.[key] ?? 0;
  /** What stopped or fell asleep did so some hours ago. */
  const from = now === undefined ? 3 + Math.round(hash(seed, 4) * 26) : 0;
  const rhythm = (back: number) =>
    key === "cpu" ? (0.45 + 0.8 * wave(hourOfDay(back), 14)) * (0.7 + 0.6 * hash(seed, back)) : 0.86 + 0.16 * hash(seed, Math.floor(back / 9)) + 0.06 * hash(seed, back);
  return (back) => (back < from || back >= HOURS ? undefined : Math.min(key === "cpu" ? 0.97 : Infinity, (usual * rhythm(back)) / (now === undefined ? 1 : rhythm(0))));
}
const mib = (bytes: number) => (bytes < 1024 ** 3 ? `${Math.round(bytes / 1024 ** 2)} MiB` : `${(bytes / 1024 ** 3).toFixed(1)} GiB`);

/** Of a process: its share of one core, and its memory. There is nothing inside it to name. */
export function tracksOfProcess(history: History, process: Process): readonly Track[] {
  const node = process.owner.type === "node" ? process.owner.id : INSTANCES.find(({ id }) => id === process.owner.id)?.nodeId;
  if (!history.machines.some(({ id }) => id === node)) return [];
  if (!PROCESSES.some((other) => other.name === process.name && other.cpu)) return [];
  return (["cpu", "memory"] as const).map((key): Track => {
    const hourly = hourlyOfProcess(process, key);
    const whole = measuring(history.period, history.hours)(process.id, hourly, highest);
    const say = (value: number | undefined) => (value === undefined ? "–" : key === "cpu" ? percent(value) : mib(value));
    const label = key === "cpu" ? "CPU" : "Memory";
    return {
      id: key,
      label,
      page: "Processes",
      value: (at) => say(at === undefined ? whole.total : whole.values[at]),
      ...(key === "cpu" && { whose: () => "of one core" }),
      words: since(history, hourly, whole.total),
      form: "lines",
      values: whole.values,
      parts: [{ key: `process:${process.id}`, name: process.name, values: whole.values }],
      ...(key === "cpu" && { top: 1 }),
      marked: true,
      peak: say,
      summary: `${label} of ${process.name}: at most ${say(whole.total)}${awayReason(process) ? `. ${awayReason(process)}` : ""}.`,
    };
  });
}
