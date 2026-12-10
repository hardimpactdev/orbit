import { useEffect, useRef, useState } from "react";
import { MOCK_PROCESSES, MOCK_TOOLS, type ScenarioId } from "../../data";

// Simulated agent state for the lab: networks, tool updates and processes.

export type UpdateState = "available" | "queued" | "updating" | "waiting" | "done";
export type ProcessState = "running" | "stopped" | "starting" | "stopping" | "restarting";
export type ProcessAction = "start" | "stop" | "restart";

export const UPDATABLE = MOCK_TOOLS.filter((t) => t.outdated);

const UPDATE_MS = 1400;
const CONNECT_MS = 900;
const PROCESS_MS = 900;

function initialUpdates(scenario: ScenarioId): Record<string, UpdateState> {
  if (scenario === "maintenance") {
    return { git: "done", gh: "updating", ghostty: "waiting", "1password": "queued" };
  }
  return Object.fromEntries(UPDATABLE.map((t) => [t.name, "available" as const]));
}

export function useOrbitState(scenario: ScenarioId) {
  const [activeId, setActiveId] = useState<string | null>("home");
  const [connectingId, setConnectingId] = useState<string | null>(null);
  const [reachable, setReachable] = useState(scenario !== "offline");
  const [updates, setUpdates] = useState(() => initialUpdates(scenario));
  const [processes, setProcesses] = useState<Record<string, ProcessState>>(() =>
    Object.fromEntries(MOCK_PROCESSES.map((s) => [s.name, s.status])),
  );
  const quitApps = useRef(new Set<string>());

  const online = activeId !== null && reachable;

  useEffect(() => {
    if (!connectingId) return;
    const timer = setTimeout(() => {
      setActiveId(connectingId);
      setConnectingId(null);
      setReachable(true);
    }, CONNECT_MS);
    return () => clearTimeout(timer);
  }, [connectingId]);

  // One update at a time. A cask whose app is open waits until the person quits it.
  useEffect(() => {
    if (!online) return;
    const running = UPDATABLE.find((t) => updates[t.name] === "updating");
    if (running) {
      const timer = setTimeout(() => setUpdates((u) => ({ ...u, [running.name]: "done" })), UPDATE_MS);
      return () => clearTimeout(timer);
    }
    const next = UPDATABLE.find((t) => updates[t.name] === "queued");
    if (next) {
      const blocked = next.needsQuit && !quitApps.current.has(next.name);
      const timer = setTimeout(
        () => setUpdates((u) => ({ ...u, [next.name]: blocked ? "waiting" : "updating" })),
        250,
      );
      return () => clearTimeout(timer);
    }
  }, [updates, online]);

  useEffect(() => {
    const busy = Object.entries(processes).filter(([, s]) => s === "starting" || s === "stopping" || s === "restarting");
    if (busy.length === 0) return;
    const timer = setTimeout(
      () =>
        setProcesses((s) => {
          const next = { ...s };
          for (const [name, state] of busy) next[name] = state === "stopping" ? "stopped" : "running";
          return next;
        }),
      PROCESS_MS,
    );
    return () => clearTimeout(timer);
  }, [processes]);

  const toggleNetwork = (id: string) => {
    if (connectingId) return;
    if (activeId === id) {
      setActiveId(null);
      return;
    }
    // Only one Orbit network at a time: joining one leaves the other.
    setActiveId(null);
    setConnectingId(id);
  };

  const queue = (names: string[]) =>
    setUpdates((u) => {
      const next = { ...u };
      for (const name of names) if (next[name] === "available") next[name] = "queued";
      return next;
    });

  /** Queue updates after the person agreed that the listed apps may quit. */
  const queueWithQuit = (names: string[]) => {
    for (const name of names) quitApps.current.add(name);
    queue(names);
  };

  const quitAndUpdate = (name: string) => {
    quitApps.current.add(name);
    setUpdates((u) => ({ ...u, [name]: "queued" }));
  };

  const controlProcess = (name: string, action: ProcessAction) =>
    setProcesses((s) => ({
      ...s,
      [name]: action === "start" ? "starting" : action === "stop" ? "stopping" : "restarting",
    }));

  const states = UPDATABLE.map((t) => updates[t.name]);
  const done = states.filter((s) => s === "done").length;
  const progress = {
    total: UPDATABLE.length,
    done,
    pending: UPDATABLE.length - done,
    available: UPDATABLE.filter((t) => updates[t.name] === "available").map((t) => t.name),
    inFlight: states.some((s) => s === "queued" || s === "updating" || s === "waiting"),
    updatingNow: states.includes("updating"),
    waiting: UPDATABLE.find((t) => updates[t.name] === "waiting"),
  };

  return {
    network: { activeId, connectingId, reachable, toggle: toggleNetwork },
    online,
    updates,
    progress,
    queue,
    queueWithQuit,
    quitAndUpdate,
    processes,
    controlProcess,
  };
}

export type OrbitState = ReturnType<typeof useOrbitState>;
