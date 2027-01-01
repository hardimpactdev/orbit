// The Pull requests page: an overview over the list. Recommended is the one of `rows.ts`, what is open and what holds it,
// what was merged and how long that took; `stations.ts` is the alternative, a row for each station on the way.
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { PullRequestRows, PullRequestTools, NoPullRequests, usePullRequestFilters, type OpenView } from "../../PullRequestsPanel";
import type { PullRequestRecord } from "../../pullRequestFixture";
import { pullRequestId } from "../../pullRequestFixture";
import { PERIODS } from "../recording/clock";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { historyOf } from "../recording/history";
import { Findings, ListEnd, NarrowedTo, OnlyFilter, shortMoment, usePages } from "../recording/Narrowed";
import { Recording } from "../recording/Recording";
import { beginOf, momentAt } from "../recording/summary";
import { count, plural } from "../recording/words";
import { EmptyState, Failed, Loading, Page, PanelBarButton, PanelBarDivider, useLabChoice, type Place } from "../shared";
import { endedAt, pullsIn, STATES, tookOf, type Pull, type State } from "./fixture";
import { countedIn, lasting } from "./measures";
import { GROUPS, isOpen, reasonOf, REASONS, reasonsOf, type Group, type Reason } from "./reasons";
import { overviewRows, slugOf, type Choice } from "./rows";
import { stationRows } from "./stations";
import "./pull-requests.css";

const VIEWS: readonly OpenView[] = [
  { id: "open", label: "All open", pill: "Open", matches: isOpen },
  ...(["ready", "review", "changes-requested", "in-progress", "queued", "checks-failed", "conflicts", "draft"] as const satisfies readonly Reason[]).map(
    (reason): OpenView => ({ id: reason, label: REASONS[reason], pill: REASONS[reason], matches: (pr) => isOpen(pr) && reasonOf(pr) === reason }),
  ),
  ...(Object.keys(GROUPS) as Group[]).map((id): OpenView => ({ id, label: GROUPS[id].label, pill: GROUPS[id].label, quiet: true, matches: (pr) => isOpen(pr) && (GROUPS[id].reasons as readonly Reason[]).includes(reasonOf(pr)) })),
];
const PAGE = 50;

interface Props {
  /** The `section` in the URL: `closed`, the id of a view, or empty for all open. */
  readonly view: string;
  readonly onView: (view: string) => void;
  readonly onOpen: (id: string) => void;
}
export function PullRequestsPage({ view, onView, onOpen }: Props) {
  const design = useLabChoice("Mission Control", "pullRequestsOverview", "Pull requests overview", ["recommended", "by station"]);
  const state = useLabChoice("Mission Control", "pullRequestsState", "Pull requests", STATES) as State;
  // What the panel without Mission Control can be: nobody is signed in, or nothing can be read
  const data = useLabChoice("Pull requests", "data", "List", ["list", "none", "signed out", "no CLI", "no server"]);
  const fleet = useFleet();
  const fresh = state === "nothing yet" || !!fleet.scene.fresh;
  const history = useMemo(() => (state === "nothing yet" ? historyOf(fleet.period, { fresh: true, calm: true }) : fleet.history), [state, fleet.period, fleet.history]);
  const pulls = useMemo(() => pullsIn(state, fleet.scene), [state, fleet.scene]);
  const counted = useMemo(() => countedIn(pulls, history), [pulls, history]);
  const opening = useRowState(fleet, design === "recommended" ? "open" : "checks", "Pull requests");
  const filters = usePullRequestFilters();
  const { project, author, setProject, setAuthor, finds } = filters;
  /** Of the closed ones only those that were merged in the period, and of these only the slowest. */
  const [merged, setMerged] = useState(false);
  const [slow, setSlow] = useState<number>();
  const [moment, setMoment] = useState<number>();
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  // Rows measure themselves again at a new width
  useLayoutEffect(() => {
    if (!box.current) return;
    const observer = new ResizeObserver(([entry]) => setWidth(Math.round(entry!.contentRect.width)));
    observer.observe(box.current);
    return () => observer.disconnect();
  }, [state, data, fleet.state]);
  // Another period has other moments
  useEffect(() => {
    setMoment(undefined);
    setSlow(undefined);
  }, [history.period]);

  const closed = view === "closed";
  const single = new Set(pulls.map((pr) => pr.project)).size === 1;
  const is = (choice: Choice) => view === choice.view && project === (choice.project ?? null) && author === (choice.author ?? null) && slow === choice.slow && merged === (choice.view === "closed");
  /** What a name or a number up there stands for, and nothing else but a moment of what was merged. A second press lets go. */
  const choose = (choice: Choice) => {
    const off = is(choice);
    const { view: next, project, author, slow }: Choice = off ? { view: moment === undefined || !closed ? "" : "closed" } : choice;
    setProject(project ?? null);
    setAuthor(author ?? null);
    setSlow(slow);
    setMerged(next === "closed");
    if (next !== "closed") setMoment(undefined);
    onView(next);
  };
  /** A moment shows what was merged in it. */
  const chooseMoment = (next: number | undefined) => {
    setMoment(next);
    setMerged(next !== undefined);
    if (next === undefined) setSlow(undefined);
    onView(next === undefined ? "" : "closed");
  };
  const look = (next: string) => {
    setMerged(false);
    setSlow(undefined);
    setMoment(undefined);
    onView(next);
  };
  const reset = () => {
    filters.clear();
    look("");
  };
  const links = useLinks((pr: PullRequestRecord) => [`pull:${pullRequestId(pr)}`, `project:${slugOf(pr.project)}`, `author:${pr.author}`, ...(isOpen(pr) ? keysOf(reasonOf(pr)) : [])]);
  const tracks = useMemo(
    () => (design === "recommended" ? overviewRows(pulls, counted, single, { is, choose, moment }) : stationRows(pulls, counted, { is, choose, moment })),
    [design, pulls, counted, single, view, project, author, slow, merged, moment],
  );

  const within = useMemo(() => {
    const time = moment === undefined ? undefined : momentAt(history, moment);
    const openView = VIEWS.find(({ id }) => id === view) ?? VIEWS[0]!;
    const in_ = (pr: Pull) => {
      if (!closed) return openView.matches(pr);
      if (isOpen(pr)) return false;
      if (!merged) return true;
      const end = endedAt(pr)!;
      return pr.state === "merged" && (time ? end >= time.from && end < time.to : end >= beginOf(history)) && (slow === undefined || tookOf(pr) >= slow);
    };
    const rows = pulls.filter(in_);
    return slow === undefined ? rows.sort((a, b) => a.updated - b.updated) : rows.sort((a, b) => tookOf(b) - tookOf(a));
  }, [pulls, history, view, closed, merged, slow, moment]);
  const rows = within.filter(finds);

  if (data !== "list" || fleet.state === "error" || state === "error" || state === "no access")
    return (
      <Page label="Pull requests">
        {fleet.state === "error" || state === "error" || data === "no server" ? (
          <Failed title="Pull requests not loaded" message="The Hub did not answer in time." retry={() => {}} />
        ) : data === "none" ? (
          <EmptyState icon="pull-request" title="No pull requests">
            Once a repository of one of your projects has one, it shows here.
          </EmptyState>
        ) : (
          <EmptyState icon="lock" title="Orbit cannot read pull requests">
            Its GitHub App needs to be installed for your repositories.
          </EmptyState>
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  const { span } = PERIODS[history.period];
  const when = moment === undefined ? `Last ${span}` : shortMoment(history, moment);
  const said = [closed && merged && "Merged", project, author, slow !== undefined && `over ${lasting(slow)}`, closed && merged && when.toLowerCase().replace(/^(sat|sun|mon|tue|wed|thu|fri|today)/, (day) => day[0]!.toUpperCase() + day.slice(1))].filter(Boolean).join(" · ");
  const inPeriod = counted.merged.every.all.total ?? 0;
  return (
    <Page
      label="Pull requests"
      period={<PeriodFilter />}
      rows={
        <>
          {state === "GitHub refused" && (
            <Findings state="attention">
              <span>GitHub refuses Orbit until 14:41, because it has asked too often this hour. This is how it was at 14:12.</span>
            </Findings>
          )}
          <Recording
            history={history}
            tracks={tracks}
            open={(to: Place) => to.item && onOpen(to.item)}
            waiting={loading}
            notes={opening.notes}
            {...links.rows}
            {...(!links.rows.marked && reasonsOf(view) && { marked: [`reason:${view}`, `stage:${view}`] })}
            chosen={moment}
            onChoose={chooseMoment}
            long
          />
        </>
      }
      tools={
        <div className="pr-list mcx-pulls-part" ref={box}>
          <PullRequestTools
            {...filters}
            records={pulls}
            views={VIEWS}
            view={view}
            onView={look}
            width={width}
            only={
              closed &&
              merged && (
                <>
                  <PanelBarDivider />
                  <OnlyFilter label="Time" icon="scheduled" value={when} clear={() => look("closed")} />
                  {slow !== undefined && (
                    <>
                      <PanelBarDivider />
                      <OnlyFilter label="Duration" icon="clock" value={`Over ${lasting(slow)}`} clear={() => setSlow(undefined)} />
                    </>
                  )}
                </>
              )
            }
            end={
              closed &&
              merged && (
                <PanelBarButton icon="close" className="mcx-narrowed-reset mcx-pulls-reset" label={`${count(rows.length)} of ${count(inPeriod)} merged shown. Show all open`} data-tip="Show all open" onClick={reset}>
                  <span className="mcx-narrowed-count">
                    {count(rows.length)} of {count(inPeriod)}
                  </span>
                </PanelBarButton>
              )
            }
          />
        </div>
      }
    >
      {loading ? (
        <Loading label="Loading pull requests…" />
      ) : (
        <>
          {closed && merged && <NarrowedTo shown={rows.length} of={inPeriod} reset={reset} said={said} />}
          <List key={[view, project, author, slow, moment, history.period].join("|")} rows={rows} width={width} onOpen={onOpen} links={links.list} closed={closed} merged={closed && merged} fresh={fresh} narrowed={filters.used > 0 || (!closed && !!reasonsOf(view))} clear={reset} />
        </>
      )}
    </Page>
  );
}
/** Every name that an open one is behind. */
const keysOf = (reason: Reason) => [reason, ...(Object.keys(GROUPS) as Group[]).filter((id) => (GROUPS[id].reasons as readonly Reason[]).includes(reason))].flatMap((id) => [`reason:${id}`, `stage:${id}`]);

function List({
  rows,
  width,
  onOpen,
  links,
  closed,
  merged,
  fresh,
  narrowed,
  clear,
}: {
  rows: readonly Pull[];
  width: number;
  onOpen: (id: string) => void;
  links: ReturnType<typeof useLinks<PullRequestRecord>>["list"];
  closed: boolean;
  /** Only merged ones: each says how long that took. */
  merged: boolean;
  /** Orbit has only just begun to look. */
  fresh: boolean;
  narrowed: boolean;
  clear: () => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const { loaded, more, older, load } = usePages(box, rows.length, PAGE);
  return (
    <div ref={box} className="pr-list mcx-pulls-part">
      {rows.length ? (
        <>
          <PullRequestRows rows={rows.slice(0, loaded)} width={width} onOpen={onOpen} marked={links.marked} onPoint={links.onPoint} ended={merged ? (pr) => `Merged after ${lasting(tookOf(pr))}` : undefined} />
          {rows.length > PAGE && (
            <ListEnd older={older} what="pull requests" onMore={more ? load : undefined} more="Load more">
              {count(Math.min(loaded, rows.length))} of {plural(rows.length, "pull request")} shown.
            </ListEnd>
          )}
        </>
      ) : narrowed ? (
        <NoPullRequests used={1} clear={clear} />
      ) : (
        <p className="pr-list-empty">{closed ? (fresh ? "None was merged or closed since Orbit looks." : "None was merged or closed.") : "Nothing is open."}</p>
      )}
    </div>
  );
}
