// How much of a limit is used, as everywhere in Mission Control: a meter fills, and is amber where the limit is used up
// before it starts again at the rate of now, as the row over the list says it. A provider has a short limit and a long
// one; one that has a single limit has the long one.
import { until } from "../recording/Ahead";
import { limitsOf, type Limit } from "../recording/outlook";
import { percent } from "../recording/words";
import { Meter, type Column } from "../shared";
import type { Account } from "./fixture";

const shortOf = (limits: readonly Limit[]) => (limits.length > 1 ? limits[0] : undefined);
const longOf = (limits: readonly Limit[]) => limits.at(-1);
/** "5h", "7d", and "1d" for a daily one. */
const nameOf = ({ label }: Limit) => (label === "Daily" ? "1d" : label);

const LimitMeter = ({ limit }: { limit: Limit }) => {
  const { used, even, out, resets } = limit;
  const tip = [
    [`${percent(used)} used`, even !== undefined && `${percent(even)} with an even use`].filter(Boolean).join(", "),
    [out && `used up in ${until(out)}`, resets && `starts again in ${until(resets)}`].filter(Boolean).join(", "),
  ].filter(Boolean);
  return (
    <span className="mcx-ai-router-limit" data-tip={tip.map((words) => words[0]!.toUpperCase() + words.slice(1)).join(". ")}>
      <Meter label={nameOf(limit)} ratio={used} warn={out ? 0 : 2} bad={2} />
    </span>
  );
};

/** The columns of a table of what has limits: how much of each is used and when that starts again. Narrow, the long one
 *  stays: it is the one that keeps a provider out for days. */
export function limitColumns<Row>(accountsOf: (row: Row) => readonly Account[]): readonly Column<Row>[] {
  const short = (row: Row) => shortOf(limitsOf(accountsOf(row)));
  const long = (row: Row) => longOf(limitsOf(accountsOf(row)));
  const column = (key: string, label: string, limit: typeof short, from?: number): Column<Row> => ({
    key,
    label,
    flex: true,
    ...(from && { from }),
    cell: (row) => (limit(row) ? <LimitMeter limit={limit(row)!} /> : "—"),
    sort: (row) => limit(row)?.used ?? -1,
  });
  const resets = (key: string, limit: typeof short, from: number): Column<Row> => ({
    key,
    label: "Resets in",
    width: "104px",
    from,
    cell: (row) => (limit(row)?.resets ? until(limit(row)!.resets!) : "—"),
    sort: (row) => limit(row)?.resets ?? 1e15,
  });
  return [column("short", "Short limit used", short, 560), resets("short-resets", short, 860), column("long", "Long limit used", long), resets("long-resets", long, 860)];
}
/** The same in a narrow row's second line. */
export function limitWords(accounts: readonly Account[], out: readonly string[]) {
  const limits = limitsOf(accounts);
  const [short, long] = [shortOf(limits), longOf(limits)];
  return [
    out.includes("short") && short && `${nameOf(short)} ${percent(short.used)}`,
    out.includes("long-resets") && long?.resets && `${short ? `${nameOf(long)} resets` : "Resets"} in ${until(long.resets)}`,
  ].filter(Boolean);
}
export const usedText = (accounts: readonly Account[]) => limitsOf(accounts).map((limit) => `${nameOf(limit)} ${percent(limit.used)}`).join(" · ");
