// What Operations, Processes and Schedules have in common: the clock of their fixtures, values that lead to an
// instance or a node or can be copied, the result of an action, and the log that follows.
import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  Copy,
  Detail,
  DetailNotice,
  Failed,
  instanceById,
  instanceName,
  Loading,
  LogPane,
  NODES,
  nodeById,
  PanelBarButton,
  PROJECTS,
  PropertyLink,
  useLabChoice,
  usePrompt,
  type Order,
  type Place,
} from "../shared";
import "./processes.css";

const LOADED = Date.parse("2026-12-29T14:32:00Z");
/** The fixtures' clock. It stands at one moment when the page loads and runs from there. */
export const now = () => LOADED + performance.now();
/** A moment before the page loaded. */
export const before = (seconds: number) => LOADED - seconds * 1000;

export function useNow(active: boolean) {
  const [time, setTime] = useState(now);
  // Counts the seconds of what runs
  useEffect(() => {
    if (!active) return;
    setTime(now());
    const timer = setInterval(() => setTime(now()), 1000);
    return () => clearInterval(timer);
  }, [active]);
  return time;
}

export const utc = (time?: number) =>
  time === undefined ? "—" : `${new Date(time).toISOString().slice(0, 19).replace("T", " ")} UTC`;
export const clock = (time: number) => new Date(time).toISOString().slice(11, 19);

export function ago(time: number, at: number) {
  const seconds = Math.max(0, Math.round((at - time) / 1000));
  if (seconds < 5) return "just now";
  if (seconds < 60) return `${seconds}s ago`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.round(minutes / 60);
  return hours < 24 ? `${hours}h ago` : `${Math.round(hours / 24)}d ago`;
}

export function duration(ms?: number) {
  if (ms === undefined) return "—";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = Math.floor(ms / 1000);
  const [hours, minutes, rest] = [Math.floor(seconds / 3600), Math.floor((seconds % 3600) / 60), seconds % 60];
  if (hours) return minutes ? `${hours}h ${minutes}m` : `${hours}h`;
  if (!minutes) return `${rest}s`;
  return rest ? `${minutes}m ${rest}s` : `${minutes}m`;
}

/** What a process or a schedule belongs to: an instance, or a node itself. */
export interface Owner {
  readonly type: "instance" | "node";
  readonly id: string;
}
export const ownerName = ({ type, id }: Owner) => (type === "node" ? nodeById(id)!.name : instanceName(instanceById(id)!));
export const ownerNode = ({ type, id }: Owner) => nodeById(type === "node" ? id : instanceById(id)!.nodeId)!;
export const ownerProject = ({ type, id }: Owner) => (type === "node" ? undefined : instanceById(id)!.projectId);

export const NODE_NAMES = NODES.map((node) => node.name);
/** The nodes that these records are on, in the order of their numbers. */
export const namesOf = (rows: readonly { readonly owner: Owner }[]) =>
  [...new Set(rows.map(({ owner }) => ownerNode(owner).name))].sort((a, b) => a.localeCompare(b, "en", { numeric: true }));
export const PROJECT_NAMES = PROJECTS.map((project) => project.slug).sort();

/** The records of each node, in the fleet's order. */
export const perNode = <Row extends { readonly owner: Owner }>(rows: readonly Row[]) =>
  NODES.map((node) => ({ node, rows: rows.filter((row) => ownerNode(row.owner).id === node.id) })).filter(
    (group) => group.rows.length > 0,
  );

/** The next order after a click on a heading: figures and times start with the largest, words with A. */
export const orderBy = (next: Order, last: Order | undefined, figures: readonly string[]): Order =>
  next.key === last?.key ? next : { key: next.key, descending: figures.includes(next.key) };

export const matches = (search: string, ...values: readonly (string | undefined)[]) =>
  values.some((value) => value?.toLowerCase().includes(search.trim().toLowerCase()));

export const OwnerLink = ({ owner, open }: { owner: Owner; open: (to: Place) => void }) => (
  <PropertyLink onClick={() => open({ view: owner.type === "node" ? "nodes" : "instances", item: owner.id })}>
    {ownerName(owner)}
  </PropertyLink>
);
export const NodeLink = ({ owner, open }: { owner: Owner; open: (to: Place) => void }) => (
  <PropertyLink onClick={() => open({ view: "nodes", item: ownerNode(owner).id })}>{ownerNode(owner).name}</PropertyLink>
);

/** A value that is cut where there is no room, with a button that copies all of it. */
export const Copied = ({ value, label, mono, bad }: { value: string; label: string; mono?: boolean; bad?: boolean }) => (
  <>
    <span className={`mc-cut${mono ? " mcx-processes-mono" : ""}${bad ? " mcx-processes-bad" : ""}`} data-tip={value}>
      {value}
    </span>
    <Copy value={value} label={`Copy ${label}`} />
  </>
);

/** The page of a record that is still being read, or could not be. */
export const Unread = ({
  list,
  what,
  loading,
  retry,
  onBack,
}: {
  list: string;
  what: string;
  loading: boolean;
  retry: () => void;
  onBack: () => void;
}) => (
  <Detail list={list} current={what} onBack={onBack} title={what}>
    {loading ? (
      <Loading label={`Loading ${what[0]!.toLowerCase()}${what.slice(1)}…`} />
    ) : (
      <Failed title={`${what} not loaded`} message="The Hub did not answer in time." retry={retry} />
    )}
  </Detail>
);

/** What an action on the page led to, under its title: done, or why not. */
export function useOutcome() {
  const prompt = usePrompt();
  const [problem, setProblem] = useState<{ lead: string; text: string } | null>(null);
  const [busy, setBusy] = useState("");
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);
  return {
    /** The action that runs now. */
    busy,
    /** Does it after the moment the Hub takes. `run` gives the words for what happened, if it needs any. */
    start(name: string, run: () => string | { lead: string; text: string } | undefined) {
      setBusy(name);
      timer.current = window.setTimeout(() => {
        const outcome = run();
        setBusy("");
        if (outcome) setProblem(typeof outcome === "string" ? null : outcome);
        if (typeof outcome === "string") prompt.tell(outcome);
      }, 900);
    },
    view: problem ? (
      <DetailNotice tone="error" lead={problem.lead}>
        {problem.text}
      </DetailNotice>
    ) : (
      prompt.view
    ),
  };
}

/**
 * A record's log. While it is live a line arrives every few seconds, out of `next` if there is one; Pause holds
 * what shows, and the lines that came meanwhile follow with Resume.
 */
export function RecordLog({
  lines,
  next,
  live = true,
  fill,
  actions,
}: {
  lines: readonly string[];
  next?: readonly string[] | undefined;
  live?: boolean;
  /** It takes all of the page that is left. */
  fill?: boolean;
  actions?: ReactNode;
}) {
  const state = useLabChoice("Mission Control", "log", "Log", ["live", "loading", "no lines", "unavailable"]);
  const [arrived, setArrived] = useState<readonly string[]>([]);
  const [held, setHeld] = useState<number>();
  const runs = live && state === "live";
  // Lets lines arrive
  useEffect(() => {
    if (!runs || !next?.length) return;
    const timer = setInterval(
      () => setArrived((before) => [...before, `${clock(now())} ${next[before.length % next.length]!}`].slice(-500)),
      2600,
    );
    return () => clearInterval(timer);
  }, [runs, next]);
  const all = state === "live" ? [...lines, ...arrived] : [];
  const shown = held === undefined ? all : all.slice(0, held);
  const waiting = all.length - shown.length;
  const count = `${shown.length} ${shown.length === 1 ? "line" : "lines"}`;
  return (
    <LogPane
      label="Log"
      {...(fill && { fill })}
      lines={shown}
      loading={state === "loading"}
      error={state === "unavailable" ? "Access to this log was revoked." : undefined}
      empty="No log lines yet."
      note={
        state !== "live" || !shown.length
          ? undefined
          : held !== undefined
            ? `Paused · ${waiting ? `${waiting} new` : count}`
            : runs
              ? `Live · ${count}`
              : count
      }
      actions={
        <>
          {actions}
          {runs && (
            <PanelBarButton
              icon={held === undefined ? "pause" : "play"}
              label={held === undefined ? "Pause log" : "Resume log"}
              aria-pressed={held !== undefined}
              onClick={() => setHeld(held === undefined ? all.length : undefined)}
            />
          )}
        </>
      }
    />
  );
}
