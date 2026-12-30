// What Prometheus has to hold of the cAdvisor of a Node with Instances and Docker.

type Labels = Record<string, string>;

const metrics = ["container_cpu_usage_seconds_total", "container_memory_working_set_bytes"];

/// What is wrong with the series `kept` of one Node's cAdvisor: a metric without the Node, the `instance` or the Docker
/// container with the ID `container`, or a group that is none of these kinds. Each metric is on its own, so one cannot stand in for another.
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
  const other = new Set(kept.flatMap(({ id }) => (id === undefined || whole.test(id) ? [] : [`unexpected ${id}`])));
  return [...missing, ...other];
}
