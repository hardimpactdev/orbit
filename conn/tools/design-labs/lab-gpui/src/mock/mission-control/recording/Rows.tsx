// The rows that a resource's page opens with: some of the Dashboard's, on the page of what they are about. There a name
// leads on to the thing itself, and nothing leads to where one is already.
import { Button, type Place } from "../shared";
import type { Fleet } from "./fleet";
import type { Track } from "./tracks";

/** What the rows need to know of the page they stand on. */
interface Own {
  /** The page's id, `nodes`. */
  readonly view: string;
  /** The thing a row's number is of, which its number then leads to. */
  readonly itemOf?: (whose: string) => string;
}
/** The Dashboard's rows with these ids, in this order. One to three, so that the list under them stays in view. */
export const rowsOn = ({ tracks }: Fleet, own: Own, ids: readonly string[]): readonly Track[] =>
  ids.map((id) => onPage(tracks.find((track) => track.id === id)!, own));

/** A row on a page: what leads to that page leads nowhere. */
export function onPage(track: Track, { view, itemOf }: Own): Track {
  const whose = itemOf && track.whose?.();
  const leads = (to: Place | undefined) => !!to && (to.view !== view || !!to.item || !!to.section);
  return {
    ...track,
    to: whose ? { view, item: itemOf(whose) } : leads(track.to) ? track.to : undefined,
    page: whose ?? track.page,
    entries: (at, pointed) => track.entries!(at, pointed).map(({ to, ...entry }) => ({ ...entry, ...(to && leads(to) && { to }) })),
  };
}

/** What stands in a row whose data did not come. */
export const NotLoaded = ({ what, retry }: { what: string; retry: () => void }) => (
  <>
    <span>{what} not loaded. The Hub did not answer in time.</span>
    <Button icon="refresh" onClick={retry}>
      Try again
    </Button>
  </>
);
