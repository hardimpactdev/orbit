// The rows of one machine: the Dashboard's about machines, of it alone. There a name is a machine; here it is what
// runs on this one, its instances and the node itself, and together they come to the row's number.
import { RECORDS } from "../instances/fixture";
import type { NodeRecord } from "../nodes/fixture";
import { PROCESSES } from "../processes/fixture";
import type { Owner } from "../processes/workload";
import { INSTANCES, instanceName, type Place } from "../shared";
import { bucketsOf, hash, startOf } from "./clock";
import { knownIn, type History, type Load, type Measure } from "./history";
import { fillingOf, NOW } from "./outlook";
import { listed, MORE_LINES, tracksOf, type Entry, type Track, type Words } from "./tracks";
import { percent, start, when } from "./words";

const GIB = 1024 ** 3;
/** What runs on a machine, with its weight in each measure at an hour. */
interface Tenant {
  readonly id: string;
  readonly name: string;
  readonly to?: Place;
  readonly weight: Readonly<Record<Load, (back: number) => number>>;
}
const processes = (type: Owner["type"], id: string) => {
  const own = PROCESSES.filter(({ owner }) => owner.type === type && owner.id === id);
  return { cpu: own.reduce((all, { cpu = 0 }) => all + cpu, 0), memory: own.reduce((all, { memory = 0 }) => all + memory / GIB, 0) };
};
function tenantsOf(node: string): readonly Tenant[] {
  const itself = processes("node", node);
  return [
    {
      id: "itself",
      name: "The node itself",
      weight: { cpu: () => itself.cpu + 0.2, memory: () => itself.memory + 0.9, disk: () => 46 },
    },
    ...INSTANCES.filter(({ nodeId }) => nodeId === node).map((instance, index): Tenant => {
      const record = RECORDS.find(({ id }) => id === instance.id);
      const own = processes("instance", instance.id);
      const visits = (record?.analytics?.visitors["24h"] ?? 0) / 4000;
      const seed = index + 60;
      /** One that sleeps now was awake until some hours ago, and takes only disk since. */
      const since = record?.power === "Asleep" ? 5 + Math.round(hash(seed, 1) * 30) : 0;
      const awake = (back: number) => (back < since ? 0 : 1);
      return {
        id: `instance:${instance.id}`,
        name: instanceName(instance),
        to: { view: "instances", item: instance.id },
        weight: {
          cpu: (back) => awake(back) * (own.cpu + visits + 0.1) * (0.35 + 1.3 * hash(seed, Math.floor(back / 3))),
          memory: (back) => awake(back) * (own.memory + 0.35 + visits) * (0.85 + 0.3 * hash(seed, Math.floor(back / 12), 2)),
          disk: () => 8 + 70 * hash(seed, 3) ** 2,
        },
      };
    }),
  ];
}

/** Shares in whole percents that come to the whole's: the largest fractions are rounded up. */
function wholes(shares: readonly number[], whole: number): readonly number[] {
  const left = Math.round(whole * 100) - shares.reduce((all, share) => all + Math.floor(share * 100), 0);
  const first = shares.map((share, index) => [(share * 100) % 1, index] as const).sort(([a], [b]) => b - a).slice(0, left).map(([, index]) => index);
  return shares.map((share, index) => Math.floor(share * 100) + (first.includes(index) ? 1 : 0));
}

const sizeOf = (gib: number) => (gib < 1000 ? `${gib} GiB` : `${(gib / 1000).toFixed(1)} TiB`);

/** `node` has to be one that is measured. */
export function tracksOfNode(history: History, node: NodeRecord): readonly Track[] {
  const machine = history.machines.find(({ id }) => id === node.id);
  if (!machine || !node.metrics) return [];
  const { cores, memory, disk } = node.metrics;
  const tenants = tenantsOf(node.id);
  const buckets = bucketsOf(history.period);

  function capacity(key: Load, label: string, of: string, words: (at?: number) => Words): Track {
    const { [key]: whole, hourly } = machine!;
    /** A tenant's part at an hour. */
    const partOf = (tenant: Tenant, back: number) => {
      const value = hourly[key](back);
      return value === undefined ? undefined : (value * tenant.weight[key](back)) / tenants.reduce((all, other) => all + other.weight[key](back), 0);
    };
    /** The hour that a bucket's number is of: its highest, or for a disk its last. */
    const hours = buckets.map(([first, last], at) => {
      if (key === "disk") return first;
      for (let back = first; back <= last; back++) if (hourly[key](back) === whole.values[at]) return back;
      return first;
    });
    const top = key === "disk" ? 0 : history.peaks[key][node.id]!;
    const parts = tenants
      .map((tenant): Measure & Pick<Tenant, "name" | "to"> => ({
        ...tenant,
        values: hours.map((back, at) => (whole.values[at] === undefined ? undefined : partOf(tenant, back))),
        total: partOf(tenant, top),
        before: undefined,
      }))
      .sort((a, b) => (b.total ?? 0) - (a.total ?? 0));
    const share = (value: number | undefined) => (value === undefined ? "–" : percent(value));
    const at = (measure: Measure, moment?: number) => (moment === undefined ? measure.total : measure.values[moment]);
    /** What some of them come to at a moment. */
    const together = (of: readonly Measure[], moment?: number) => {
      const all = at(whole, moment);
      if (all === undefined) return "–";
      const written = wholes(parts.map((part) => at(part, moment) ?? 0), all);
      return `${parts.reduce((sum, part, index) => sum + (of.some(({ id }) => id === part.id) ? written[index]! : 0), 0)}%`;
    };
    return {
      id: key,
      label,
      page: "Nodes",
      value: (moment) => share(at(whole, moment)),
      whose: () => of,
      words,
      form: "lines",
      values: whole.values,
      parts: [{ key: `node:${node.id}`, name: node.name, values: whole.values }, ...parts.map((part) => ({ key: part.id, name: part.name, values: part.values, quiet: true }))],
      top: 1,
      marked: key !== "disk",
      peak: percent,
      entries: (moment, pointed) =>
        listed(
          parts,
          MORE_LINES,
          pointed,
          (part): Entry => ({ key: part.id, name: part.name, value: together([part], moment), ...(part.to && { to: part.to }) }),
          (rest) => ({ value: together(rest, moment) }),
          "instances",
        ),
      summary: `${label} of ${node.name}: ${share(whole.total)} ${of}. ${parts.map((part) => `${part.name} ${share(part.total)}`).join(", ")}.`,
    };
  }
  const highest = (key: "cpu" | "memory") => (moment?: number) => ({ text: moment === undefined ? start(when(startOf(history.peaks[key][node.id]!), NOW)) : "" });
  const filling = fillingOf(machine.now.disk, machine.size, machine.daily);
  return [
    capacity("cpu", "CPU", `of ${cores.length} cores`, highest("cpu")),
    capacity("memory", "Memory", `of ${sizeOf(memory[1])}`, highest("memory")),
    capacity("disk", "Disk", `of ${sizeOf(disk[1])}`, (moment) => (moment === undefined ? { text: start(filling.words), ...(filling.soon && { tone: "warning" as const }) } : { text: "" })),
    ...vulnerable(history, node.id),
  ];
}

/** The known vulnerabilities on it, where there are any. */
function vulnerable(history: History, node: string): readonly Track[] {
  const vulnerabilities = history.safety.vulnerabilities.filter(({ places }) => places.some(({ name }) => name === node));
  const safety = { ...history.safety, vulnerabilities };
  const own = { ...history, ...knownIn(safety, history.period, history.open.total === undefined), safety };
  if (!own.open.total) return [];
  const track = tracksOf(own, []).find(({ id }) => id === "vulnerabilities")!;
  return [
    {
      ...track,
      to: undefined,
      // Where they are is known here, so a name has how serious it is
      entries: (at, pointed) =>
        track.entries(at, pointed).map(({ to: _, ...entry }) => {
          const item = vulnerabilities.find(({ id }) => entry.key === `advisory:${id}`);
          return { ...entry, ...(item && { note: item.severity }) };
        }),
    },
  ];
}
