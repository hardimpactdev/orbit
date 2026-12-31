// The rows of what runs on a machine: how much of its processor and memory an instance or a process took.
import type { InstanceRecord } from "../instances/fixture";
import { NODE_RECORDS } from "../nodes/fixture";
import { awayReason, PROCESSES, STOPPED, type Process } from "../processes/fixture";
import { ownerNode } from "../processes/workload";
import { hash, HOURS, startOf, spanOf } from "./clock";
import { highest, hourOfDay, measuring, wave, type History, type Hourly } from "./history";
import { hourlyOf, processesOf, sizeOf, type Used } from "./node";
import { NOW } from "./outlook";
import { partsOf, type Taker } from "./parts";
import { runningFor } from "./restarts";
import type { Track } from "./tracks";
import { bytes, percent, start, when } from "./words";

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

/** What a process took, hour by hour, up to what its page says now. One that stopped has none since, and none is known
 *  while its machine was not measured. */
function hourlyOfProcess(history: History, process: Process, key: Used): Hourly | undefined {
  const node = history.machines.find(({ id }) => id === ownerNode(process.owner).id);
  const now = process[key];
  const usual = now ?? PROCESSES.find((other) => other.name === process.name && other[key])?.[key];
  if (!node || !usual) return undefined;
  const seed = [...process.id].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 9973, 7);
  const from = now === undefined ? (STOPPED[process.id] ?? 3 + Math.round(hash(seed, 4) * 26)) : 0;
  /** Horizon keeps more and more until it is started again. */
  const kept = (back: number) => (process.name === "horizon" ? 0.72 + 0.5 * (1 - Math.exp(-runningFor(process, back) / 34)) : 1);
  const rhythm = (back: number) =>
    key === "cpu" ? (0.45 + 0.8 * wave(hourOfDay(back), 14)) * (0.7 + 0.6 * hash(seed, back)) : (0.93 + 0.07 * hash(seed, Math.floor(back / 9)) + 0.03 * hash(seed, back)) * kept(back);
  return (back) => (back < from || back >= HOURS || node.hourly[key](back) === undefined ? undefined : Math.min(key === "cpu" ? 0.97 : Infinity, (usual * rhythm(back)) / (now === undefined ? 1 : rhythm(0))));
}
/** The same for the period, and the hour in which it took most. */
export function loadOf(history: History, process: Process, key: Used) {
  const hourly = hourlyOfProcess(history, process, key);
  return hourly && { whole: measuring(history.period, history.hours)(process.id, hourly, highest), peak: peakOf(history, hourly), hourly };
}

/** Of a process: its share of one core, and its memory. There is nothing inside it to name. */
export function tracksOfProcess(history: History, process: Process): readonly Track[] {
  return (["cpu", "memory"] as const).flatMap((key): Track[] => {
    const load = loadOf(history, process, key);
    if (!load) return [];
    const { whole, hourly } = load;
    const say = (value: number | undefined) => (value === undefined ? "–" : key === "cpu" ? percent(value) : bytes(value));
    const label = key === "cpu" ? "CPU" : "Memory";
    return [{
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
    }];
  });
}
