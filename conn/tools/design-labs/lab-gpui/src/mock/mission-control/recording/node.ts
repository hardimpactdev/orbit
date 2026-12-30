// The rows of one machine: the Dashboard's about machines, of it alone. There a name is a machine; here it is what
// takes a part of this one, and together they come to the row's number: its instances and the node itself where it
// measures them one by one, else what it knows of itself. What fills its disk is only known by volume.
import { RECORDS } from "../instances/fixture";
import type { NodeRecord } from "../nodes/fixture";
import { PROCESSES } from "../processes/fixture";
import type { Owner } from "../processes/workload";
import { INSTANCES, instanceName } from "../shared";
import { hash, startOf } from "./clock";
import { knownIn, type History, type Hourly, type Load } from "./history";
import { fillingOf, NOW } from "./outlook";
import { partAt, partsOf, wholes, type Taker } from "./parts";
import { tracksOf, type Track, type Words } from "./tracks";
import { percent, start, when } from "./words";

const GIB = 1024 ** 3;
/** What Orbit measures of each instance and process: of its container. */
export type Used = "cpu" | "memory";

export function processesOf(type: Owner["type"], id: string, key: Used) {
  const own = PROCESSES.filter(({ owner }) => owner.type === type && owner.id === id);
  return own.reduce((all, { cpu = 0, memory = 0 }) => all + (key === "cpu" ? cpu : memory / GIB), 0);
}
/** The instances on a node, and what else runs there. */
export function runningOn(node: string, key: Used): readonly Taker[] {
  const itself = processesOf("node", node, key);
  return [
    { key: "itself", name: "The node itself", weight: () => itself + (key === "cpu" ? 0.2 : 0.9) },
    ...INSTANCES.filter(({ nodeId }) => nodeId === node).map((instance, index): Taker => {
      const record = RECORDS.find(({ id }) => id === instance.id);
      const own = processesOf("instance", instance.id, key);
      const visits = (record?.analytics?.visitors["24h"] ?? 0) / 4000;
      const seed = index + 60;
      /** One that sleeps now was awake until some hours ago. */
      const since = record?.power === "Asleep" ? 5 + Math.round(hash(seed, 1) * 30) : 0;
      return {
        key: `instance:${instance.id}`,
        name: instanceName(instance),
        to: { view: "instances", item: instance.id },
        weight: (back) => {
          if (back < since) return 0;
          return key === "cpu" ? (own + visits + 0.1) * (0.35 + 1.3 * hash(seed, Math.floor(back / 3))) : (own + visits + 0.35) * (0.85 + 0.3 * hash(seed, Math.floor(back / 12), 2));
        },
      };
    }),
  ];
}
/** The part of its node that an instance took, hour by hour. Nothing where the node is not measured. */
export function hourlyOf(history: History, instance: string, key: Used): Hourly | undefined {
  const node = INSTANCES.find(({ id }) => id === instance)?.nodeId;
  const machine = history.machines.find(({ id }) => id === node);
  if (!machine) return undefined;
  const takers = runningOn(machine.id, key);
  const own = takers.findIndex((taker) => taker.key === `instance:${instance}`);
  // In the whole percents that the node's page has, so that both say the same
  return (back) => {
    const whole = machine.hourly[key](back);
    return whole === undefined ? undefined : wholes(takers.map((taker) => partAt(machine.hourly[key], takers, taker, back)!), whole)[own]! / 100;
  };
}

/** What a machine says of itself without its instances. */
const ITSELF: Readonly<Record<Used, readonly (readonly [name: string, weight: number])[]>> = {
  cpu: [["Programs", 0.7], ["System", 0.19], ["Waiting for the disk", 0.11]],
  memory: [["Programs", 0.72], ["Shared by programs", 0.16], ["System", 0.12]],
};
const VOLUMES: Readonly<Record<NodeRecord["platform"], readonly (readonly [name: string, weight: number])[]>> = {
  linux: [["/srv", 0.71], ["/var", 0.2], ["/", 0.08], ["/boot", 0.01]],
  macos: [["Data", 0.83], ["System", 0.09], ["VM", 0.06], ["Preboot", 0.02]],
};
const known = (parts: readonly (readonly [name: string, weight: number])[], sway: number): readonly Taker[] =>
  parts.map(([name, weight], index) => ({ key: `own:${name}`, name, weight: (back) => weight * (1 - sway / 2 + sway * hash(index, Math.floor(back / 2), 71)) }));

export const sizeOf = (gib: number) => (gib < 1000 ? `${gib} GiB` : `${(gib / 1000).toFixed(1)} TiB`);

/** `node` has to be one that is measured. `each`: it measures its instances one by one. */
export function tracksOfNode(history: History, node: NodeRecord, each: boolean): readonly Track[] {
  const machine = history.machines.find(({ id }) => id === node.id);
  if (!machine || !node.metrics) return [];
  const { cores, memory, disk } = node.metrics;
  const share = (value: number | undefined) => (value === undefined ? "–" : percent(value));
  function capacity(key: Load, label: string, of: string, words: (at?: number) => Words): Track {
    const { [key]: whole, hourly } = machine!;
    const { parts, entries } = partsOf(
      history,
      { whole, hourly: hourly[key], top: key === "disk" ? 0 : history.peaks[key][node.id]!, newest: key === "disk" },
      key === "disk" ? known(VOLUMES[node.platform], 0) : each ? runningOn(node.id, key) : known(ITSELF[key], 0.3),
      key === "disk" || each ? undefined : { key: "each", name: "Not measured per instance", value: "", tip: `${node.name} knows its load as a whole, not what each instance takes` },
    );
    return {
      id: key,
      label,
      page: "Nodes",
      value: (at) => share(at === undefined ? whole.total : whole.values[at]),
      whose: () => of,
      words,
      form: "lines",
      values: whole.values,
      parts: [{ key: `node:${node.id}`, name: node.name, values: whole.values }, ...parts],
      top: 1,
      marked: key !== "disk",
      peak: percent,
      entries,
      summary: `${label} of ${node.name}: ${share(whole.total)} ${of}. ${entries().map(({ name, value }) => `${name} ${value}`).join(", ")}.`,
    };
  }
  const highest = (key: Used) => (at?: number) => ({ text: at === undefined ? start(when(startOf(history.peaks[key][node.id]!), NOW)) : "" });
  const filling = fillingOf(machine.now.disk, machine.size, machine.daily);
  return [
    capacity("cpu", "CPU", `of ${cores.length} cores`, highest("cpu")),
    capacity("memory", "Memory", `of ${sizeOf(memory[1])}`, highest("memory")),
    capacity("disk", "Disk", `of ${sizeOf(disk[1])}`, (at) => (at === undefined ? { text: start(filling.words), ...(filling.soon && { tone: "warning" as const }) } : { text: "" })),
    ...vulnerableIn(history, node.id),
  ];
}

/** The known vulnerabilities of a machine or a project, where there are any. */
export function vulnerableIn(history: History, place: string): readonly Track[] {
  const vulnerabilities = history.safety.vulnerabilities.filter(({ places }) => places.some(({ name }) => name === place));
  const safety = { ...history.safety, vulnerabilities };
  const own = { ...history, ...knownIn(safety, history.period, history.open.total === undefined), safety };
  if (!own.open.total) return [];
  const track = tracksOf(own, []).find(({ id }) => id === "vulnerabilities")!;
  return [
    {
      ...track,
      to: undefined,
      least: 6,
      // Where they are is known here, so a name has how serious it is
      entries: (at, pointed) =>
        track.entries!(at, pointed).map(({ to: _, ...entry }) => {
          const item = vulnerabilities.find(({ id }) => entry.key === `advisory:${id}`);
          return { ...entry, ...(item && { note: item.severity, fits: true }) };
        }),
    },
  ];
}
