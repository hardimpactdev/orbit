// The row that the Operations page opens with: how many there were and how many failed. A kind draws its own part, and
// narrows the list to itself.
import type { Fleet } from "./fleet";
import { rowsOn } from "./Rows";
import type { Entry, Track } from "./tracks";

/** `kind` is the one that the list is narrowed to, and `choose` narrows it. */
export function operationRow(fleet: Fleet, kind: string, choose: (kind: string) => void): Track {
  const [track] = rowsOn(fleet, { view: "operations" }, ["operations"]);
  return {
    ...track!,
    page: "the failed ones",
    parts: fleet.history.kinds.map(({ id, ran }) => ({ key: `kind:${id}`, name: id, values: ran.values })),
    entries: (at, pointed) =>
      track!.entries!(at, pointed).map(({ to: _, ...entry }): Entry => {
        const own = entry.key.startsWith("kind:") && entry.name;
        return { ...entry, ...(own && { run: () => choose(own === kind ? "" : own), tip: own === kind ? "Shows all kinds again" : `${entry.tip}. Shows only these` }) };
      }),
  };
}
