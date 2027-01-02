// The rows that the Projects page opens with: what went live, and what is vulnerable in the projects. The Dashboard
// counts the machines too, so the last line says how many of its number they are.
import type { Entry, Track } from "./tracks";
import { tracksOf } from "./tracks";
import type { Fleet } from "./fleet";
import { knownIn } from "./history";
import { rowsOn } from "./Rows";
import type { Vulnerability } from "./safety";
import { count } from "./words";

const projectsWith = ({ places }: Vulnerability) => places.flatMap(({ name, to }) => (to.view === "projects" ? [name] : []));

export function projectRows(fleet: Fleet): readonly Track[] {
  const [live] = rowsOn(fleet, { view: "projects" }, ["deployments"]);
  return [
    {
      ...live!,
      // On the Dashboard a name leads to what runs, here to the project
      entries: (at, pointed) =>
        live!.entries!(at, pointed).map(({ to: _, ...entry }): Entry => ({ ...entry, ...(entry.key.startsWith("project:") && { to: { view: "projects", item: entry.key.slice(8) } }) })),
    },
    vulnerable(fleet),
  ];
}

function vulnerable({ history }: Fleet): Track {
  const { period, open } = history;
  const fresh = open.total === undefined;
  const only = (which: (item: Vulnerability) => boolean) => ({ ...history.safety, vulnerabilities: history.safety.vulnerabilities.filter(which) });
  const safety = only((item) => projectsWith(item).length > 0);
  const own = { ...history, ...knownIn(safety, period, fresh), safety };
  const machines = knownIn(only((item) => !projectsWith(item).length), period, fresh).open;
  const track = tracksOf(own, []).find(({ id }) => id === "vulnerabilities")!;
  const names = new Set(safety.vulnerabilities.flatMap(projectsWith));
  return {
    ...track,
    label: "Project vulnerabilities",
    // A project's part of the level is as high as it has some
    parts: [...track.parts, ...[...names].map((name) => ({ key: `project:${name}`, name, quiet: true, values: knownIn(only((item) => projectsWith(item).includes(name)), period, fresh).open.values }))],
    entries: (at, pointed) => {
      const elsewhere = at === undefined ? machines.total : machines.values[at];
      return [
        ...track.entries!(at, pointed).map(({ to, ...entry }): Entry => {
          const item = safety.vulnerabilities.find(({ id }) => entry.key === `advisory:${id}`);
          return { ...entry, ...(item && { of: projectsWith(item).map((name) => `project:${name}`) }), ...(to?.item && { to }) };
        }),
        ...(elsewhere ? [{ key: "machines", name: "On machines", value: count(elsewhere), standing: "quiet" as const, to: { view: "nodes" } }] : []),
      ];
    },
  };
}
