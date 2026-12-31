// The rows that the Processes page opens with: what was started again, and what takes most of a machine. A process is the
// same here as on its own page: the highest it took in the period, and when.
import { healthOf, type Process } from "../processes/fixture";
import { ownerName } from "../processes/workload";
import { instanceById } from "../shared";
import { shortName } from "../../generatedName";
import { PERIODS, startOf } from "./clock";
import { countedRow } from "./counted";
import type { Fleet } from "./fleet";
import { counting, measuring, type Measure } from "./history";
import type { Used } from "./node";
import { NOW } from "./outlook";
import { restartsOf } from "./restarts";
import { listed, MORE_LINES, type Entry, type Pointed, type Track } from "./tracks";
import { loadOf } from "./workload";
import { bytes, count, percent, plural, start, when } from "./words";

/** What it runs for, short enough to stand beside its name. */
export function ownerShort({ owner }: Pick<Process, "owner">) {
  const instance = owner.type === "instance" ? instanceById(owner.id) : undefined;
  return instance ? `${instance.projectId}/${shortName(instance.name)}` : ownerName(owner);
}
const keyOf = ({ id }: Process) => `process:${id}`;
const pageOf = ({ id }: Process) => ({ view: "processes", item: id, section: "overview" });

/** `each`: the machines measure what runs in an instance, not only their own containers. */
export function processRows(fleet: Fleet, processes: readonly Process[], each: boolean): readonly Track[] {
  const { history, period, scene } = fleet;
  const { span } = PERIODS[period];
  const counted = counting(measuring(period, history.hours));
  const restarts = restartsOf(processes, !!scene.calm);
  const [all, crashed] = [counted("restarts", restarts), counted("crashed", restarts.filter((restart) => restart.crashed))];
  const down = processes.filter((process) => ["failed", "stopped"].includes(healthOf(process)));

  function load(key: Used, label: string, say: (value: number) => string): Track {
    const measured = processes
      .filter(({ owner }) => each || owner.type === "node")
      .flatMap((process) => {
        const found = loadOf(history, process, key);
        return found && found.whole.total !== undefined ? [{ ...found.whole, process, peak: found.peak }] : [];
      })
      .sort((a, b) => b.total! - a.total!);
    const of = (item: Measure, at?: number) => (at === undefined ? item.total : item.values[at]);
    const first = (at?: number) => measured.reduce<(typeof measured)[number] | undefined>((best, item) => ((of(item, at) ?? -1) > (best ? (of(best, at) ?? -1) : -1) ? item : best), undefined);
    const written = (value: number | undefined) => (value === undefined ? "–" : say(value));
    const drawn = measured.length > MORE_LINES ? MORE_LINES - 1 : MORE_LINES;
    /** Those of which nobody knows what they take. */
    const unknown = each ? 0 : processes.filter(({ owner }) => owner.type !== "node").length;
    const lines = MORE_LINES - (unknown ? 1 : 0);
    return {
      id: key,
      label,
      page: first() ? `${first()!.process.name} of ${ownerName(first()!.process.owner)}` : "Processes",
      to: first() && pageOf(first()!.process),
      value: (at) => written(first(at) && of(first(at)!, at)),
      whose: (at) => first(at) && `${first(at)!.process.name} · ${ownerShort(first(at)!.process)}`,
      words: (at) => {
        const top = first(at);
        if (!top) return { text: "Not measured" };
        if (at !== undefined) return { text: key === "cpu" ? "of one core" : "" };
        const time = when(startOf(top.peak), NOW);
        return { text: key === "cpu" ? `Of one core, ${time}` : start(time) };
      },
      form: "lines",
      values: history.starts.map((_, at) => first(at) && of(first(at)!, at)),
      parts: measured.map((item, index) => ({ key: keyOf(item.process), name: `${item.process.name} of ${ownerName(item.process.owner)}`, values: item.values, ...(index >= drawn && { quiet: true }) })),
      ...(key === "cpu" && { top: 1 }),
      marked: true,
      peak: say,
      entries: (at?: number, pointed?: Pointed) => [
        ...listed(
          measured,
          lines,
          pointed,
          (item): Entry => ({ key: keyOf(item.process), name: item.process.name, note: ownerShort(item.process), ...(item.process.owner.type === "instance" && { fits: false }), ...(measured.indexOf(item) < drawn && { drawn: true }), value: written(of(item, at)), to: pageOf(item.process) }),
          (rest) => ({ value: `≤ ${written(rest.reduce<number | undefined>((most, item) => Math.max(most ?? 0, of(item, at) ?? 0), undefined))}` }),
          "processes",
        ),
        ...(unknown ? [{ key: "each", name: `${count(unknown)} in instances`, note: "not measured", value: "–", tip: "Their machines know what an instance takes as a part of the whole only" }] : []),
      ],
      summary: `${label} in ${span}: ${measured.slice(0, 3).map(({ process, total, peak }) => `${process.name} of ${ownerName(process.owner)} at most ${say(total!)}, ${when(startOf(peak), NOW)}`).join("; ")}.`,
    };
  }

  return [
    countedRow({
      id: "restarts",
      label: "Restarts",
      page: "Processes",
      all,
      bad: crashed,
      second: { words: () => "after a crash", none: "none after a crash" },
      words: (at) => {
        if (at !== undefined) return { text: "" };
        return down.length ? { text: `${count(down.length)} ${down.length === 1 ? "is" : "are"} down now`, tone: "bad" } : { text: "None is down" };
      },
      sources: processes.map((process) => {
        const mine = restarts.filter((restart) => restart.process === process.id);
        return { key: keyOf(process), name: process.name, note: ownerShort(process), all: counted(process.id, mine), bad: counted(process.id, mine.filter((restart) => restart.crashed)), to: { view: "processes", item: process.id }, tip: `${process.name} of ${ownerName(process.owner)}` };
      }),
      wrong: "crashed",
      each: "restart",
      many: "processes",
      summary: `${plural(all.total ?? 0, "restart")} in ${span}, ${count(crashed.total ?? 0)} of them after a crash. ${down.length ? `Down now: ${down.map(({ name, owner }) => `${name} of ${ownerName(owner)}`).join(", ")}.` : "None is down."}`,
    }),
    load("cpu", "Busiest process", percent),
    load("memory", "Most memory", bytes),
  ];
}
