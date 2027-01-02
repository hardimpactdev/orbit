// What Prometheus has to hold of the cAdvisor of a Node with Instances and Docker.

type Labels = Record<string, string>;

const metrics = ["container_cpu_usage_seconds_total", "container_memory_working_set_bytes"];

/// What is wrong with the series `kept` of one Node's cAdvisor: a metric without the Node, the `instance` or the Docker
/// container with the ID `container`, or a group that is none of these kinds and no Process inside an Instance. Each metric is on its own, so one cannot stand in for another.
export function cadvisorGaps(kept: Labels[], instance: number, container: string): string[] {
  const kinds: [string, RegExp][] = [
    ["the Node", /^\/$/],
    ["the Instance", new RegExp(`^/lxc\\.payload\\.[^/]+_instance-${instance}$`)],
    ["the Docker container", new RegExp(`^/(system\\.slice/docker-|docker/)${container}(\\.scope)?$`)],
  ];
  const missing = metrics.flatMap((metric) => {
    const ids = new Set(kept.filter((labels) => labels.__name__ === metric).map((labels) => labels.id ?? ""));
    return kinds.filter(([, id]) => [...ids].filter((found) => id.test(found)).length !== 1).map(([kind]) => `${metric} of ${kind}`);
  });
  const whole = /^\/(lxc\.payload\.[^/]+|(system\.slice\/docker-|docker\/)[0-9a-f]{64}(\.scope)?)?$/;
  // Of an Orbit Process inside an Instance only these two metrics are there.
  const process = /^\/lxc\.payload\.[^/]+\/system\.slice\/orbit-process-[0-9]+-[a-z0-9-]+\.service$/;
  const known = ({ __name__, id }: Labels) => id === undefined || whole.test(id) || (process.test(id) && metrics.includes(__name__ ?? ""));
  const other = new Set(kept.flatMap((labels) => (known(labels) ? [] : [`unexpected ${labels.id}`])));
  return [...missing, ...other];
}

/// The CPU and memory of whole Instances by the ID in the container's name, as docs/concepts/metrics.mdx reads them. `by` names more
/// labels to keep apart. An Instance that moves is one line without `node`.
export function byInstance(kind: "cpu" | "memory", ids: number[], by: string[] = []) {
  const payload = `id=~"/lxc[.]payload[.][^/]+"`;
  const value = kind === "cpu" ? `rate(${metrics[0]}{${payload}}[5m])` : `${metrics[1]}{${payload}}`;
  const name = String.raw`"orbit_instance", "$1", "id", "/lxc\\.payload\\.[^/_]+_instance-([0-9]+)(?:-[0-9a-f]+)?"`;
  return `sum by (${[...by, "orbit_instance"].join(", ")}) (label_replace(${value}, ${name})) and on (orbit_instance) (${ids
    .map((id) => `label_replace(vector(1), "orbit_instance", "${id}", "", "")`)
    .join(" or ")})`;
}

export type Series = { metric: Labels; values: [number, string][] };

/// What keeps the samples in `found` from being one line from before `from` to after `to`, the seconds in which the exporter was
/// replaced. Nowhere may two samples be further apart than `every` seconds, or over the replacement `every` seconds more than it
/// took. A `counter` never goes back.
export function lineGaps(found: Series[], { from, to, every, counter = false }: { from: number; to: number; every: number; counter?: boolean }): string[] {
  if (found.length !== 1) return [`${found.length} lines`];
  const samples = found[0]!.values.map(([at, value]) => [at, Number(value)] as const);
  const gaps: string[] = [];
  if (samples.filter(([at]) => at < from).length < 2) gaps.push("no line before the replacement");
  if (samples.filter(([at]) => at > to).length < 2) gaps.push("no line after the replacement");
  samples.slice(1).forEach(([at, value], i) => {
    const [before, last] = samples[i]!;
    const allowed = before <= to && at >= from ? every + (to - from) : every;
    if (at - before > allowed) gaps.push(`${Math.round(at - before)} s without a sample, ${Math.round(allowed)} s allowed`);
    if (counter && value < last) gaps.push(`the counter went back from ${last} to ${value}`);
  });
  return gaps;
}

/// What keeps the samples of an Instance on its old Node, `source`, and on its new one, `destination`, from showing that it moved
/// between the seconds `left` and `arrived`. A query by the ID alone cannot tell: for five minutes the old samples answer it. So the
/// new Node needs samples of its own, enough for a rate, and the old one has none from after the move. The Nodes are scraped at
/// different seconds, so over the move up to `every` seconds are missing on either side. A `counter` has to grow on the new Node.
export function moveGaps(source: Series[], destination: Series[], { left, arrived, every, counter = false }: { left: number; arrived: number; every: number; counter?: boolean }): string[] {
  if (source.length !== 1) return [`${source.length} lines on the old Node`];
  if (destination.length !== 1) return [`${destination.length} lines on the new Node`];
  const samples = (series: Series) => series.values.map(([at, value]) => [at, Number(value)] as const);
  const [old, fresh] = [samples(source[0]!), samples(destination[0]!).filter(([at]) => at > left)];
  if (fresh.length < 2) return [`${fresh.length} samples on the new Node, a rate needs 2`];
  const gaps: string[] = [];
  const last = old.findLast(([at]) => at < left)?.[0];
  if (last === undefined) gaps.push("no line on the old Node before the move");
  if (old.some(([at]) => at > arrived)) gaps.push("the old Node still measures it after the move");
  const over = fresh[0]![0] - (last ?? fresh[0]![0]), allowed = 2 * every + (arrived - left);
  if (over > allowed) gaps.push(`${Math.round(over)} s without a sample over the move, ${Math.round(allowed)} s allowed`);
  fresh.slice(1).forEach(([at], i) => {
    const gap = at - fresh[i]![0];
    if (gap > every) gaps.push(`${Math.round(gap)} s without a sample on the new Node, ${every} s allowed`);
  });
  if (counter && fresh.at(-1)![1] <= fresh[0]![1]) gaps.push("the counter does not grow on the new Node");
  return gaps;
}
