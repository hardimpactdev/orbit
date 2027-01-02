// A list that the rows over it narrow: what it is narrowed to and to how many, how it ends with the period and goes on
// before it, and the sentence over the rows that says what needs a look. Activity and Operations have these.
import { useEffect, useState, type ReactNode, type RefObject } from "react";
import { Button, Filter, PanelBarButton, PropertyLink, StateIcon, Status } from "../shared";
import type { History } from "./history";
import { momentAt } from "./summary";
import { clock, count, monthDay, weekday } from "./words";
import "./narrowed.css";

/** A moment as short as it can be said beside other filters: "Sat 09:00–12:00", "Today 14:00–now", "26 Dec". */
export function shortMoment(history: History, at: number) {
  const { from, to } = momentAt(history, at);
  const today = at === history.starts.length - 1;
  if (history.period === "30d") return today ? "Today" : monthDay(from);
  return `${today || from >= Math.floor(history.starts.at(-1)! / 86_400_000) * 86_400_000 ? "Today" : weekday(from)} ${clock(from)}–${today ? "now" : clock(to)}`;
}

/** A filter that is only there while it is used: it is set up in the rows. */
export const OnlyFilter = ({ label, icon, value, clear }: { label: string; icon: string; value: string; clear: () => void }) => <Filter label={label} icon={icon} value={value} options={[value]} all="Any" onChange={clear} />;

interface Narrowed {
  readonly shown: number;
  readonly of: number;
  readonly reset: () => void;
}
/** In the list's bar: how many of all are shown. A press shows all again. */
export const NarrowedCount = ({ shown, of, reset }: Narrowed) => (
  <PanelBarButton icon="close" className="mcx-narrowed-reset" label={`${count(shown)} of ${count(of)} shown. Show all`} data-tip="Show all" onClick={reset}>
    <span className="mcx-narrowed-count">
      {count(shown)} of {count(of)}
    </span>
  </PanelBarButton>
);
/** Under the bar, where that has no room for what each filter says: one line says it all. */
export const NarrowedTo = ({ shown, of, reset, said }: Narrowed & { said: string }) => (
  <p className="mcx-narrowed-to">
    <span>
      {count(shown)} of {count(of)}: {said}
    </span>
    <PropertyLink action onClick={reset}>
      Show all
    </PropertyLink>
  </p>
);

export type Older = "idle" | "loading" | "failed";
/** The rows of a list a page at a time: the next one loads near the end. `fails` is for a page that does not come. */
export function usePages(box: RefObject<HTMLElement | null>, all: number, size: number, fails = false) {
  const [pages, setPages] = useState(1);
  const [older, setOlder] = useState<Older>("idle");
  const more = pages * size < all;
  useEffect(() => {
    if (older !== "loading") return;
    const timer = setTimeout(() => {
      if (fails) return setOlder("failed");
      setOlder("idle");
      setPages((count) => count + 1);
    }, 700);
    return () => clearTimeout(timer);
  }, [older, fails]);
  useEffect(() => {
    const scroller = box.current!.closest(".mcx-body")!;
    const onScroll = () => {
      if (more && older === "idle" && scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 120) setOlder("loading");
    };
    scroller.addEventListener("scroll", onScroll, { passive: true });
    return () => scroller.removeEventListener("scroll", onScroll);
  }, [more, older]);
  return { loaded: pages * size, more, older, load: () => setOlder("loading") };
}
/** How much is loaded and what the list is of, and what loads more. Without `onMore` there is nothing more. */
export const ListEnd = ({ older, what, onMore, more = `Load older ${what}`, children }: { older: Older; what: string; onMore?: (() => void) | undefined; more?: string; children: ReactNode }) => (
  <div className="mcx-list-end">
    {older === "loading" ? <Status state="running">Loading older {what}…</Status> : older === "failed" ? <Status state="failed">Older {what} did not load.</Status> : <span>{children}</span>}
    {older !== "loading" && onMore && <Button onClick={onMore}>{older === "failed" ? "Try again" : more}</Button>}
  </div>
);

/** What stands out, over the rows: an icon where it is something, and a sentence or two. */
export const Findings = ({ state, children }: { state?: "failed" | "attention" | undefined; children: ReactNode }) => (
  <div className="mcx-findings" role="status" aria-label="What stands out">
    {state && <StateIcon state={state} />}
    {children && <p>{children}</p>}
  </div>
);
