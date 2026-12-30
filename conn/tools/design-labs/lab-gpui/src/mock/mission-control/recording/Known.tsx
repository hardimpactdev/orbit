// What a list says of the vulnerabilities of one thing: whether they need a person, else how many are known.
import { Status } from "../shared";
import type { Safety } from "./safety";
import { knownAt } from "./safety";

export type Known = ReturnType<typeof knownAt>;
/** Nothing where nobody looked yet. */
export const knownOf = (safety: Safety, looked: boolean, place: string): Known | undefined => (looked ? knownAt(safety, place) : undefined);
/** In the order a list has them: what needs a person first. */
export const knownOrder = (known: Known | undefined) => (known ? known.urgent * 1000 + known.known : -1);

export function KnownCell({ known }: { known: Known | undefined }) {
  if (!known) return <span className="mcx-recording-none">—</span>;
  return (
    <span className="mcx-recording-asks">
      {known.urgent > 0 && (
        <Status state="failed">
          {known.urgent} {known.urgent === 1 ? "needs" : "need"} you
        </Status>
      )}
      <span>{known.urgent ? known.known > known.urgent && `of ${known.known}` : !known.known ? "None known" : `${known.known} known${known.fixing ? `, ${known.fixing} being fixed` : ""}`}</span>
    </span>
  );
}
