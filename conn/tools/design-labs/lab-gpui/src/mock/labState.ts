// Lab-only fixture states, edited in the State inspector. Not part of Conn.
// Each choice lives in the URL as `state.<section>.<key>`, so a link reproduces the state.
import { createContext, useContext, useEffect, useRef, useSyncExternalStore } from "react";

export type LabChoice = {
  kind: "choice";
  section: string;
  key: string;
  label: string;
  options: readonly string[];
  fallback: string;
  /** Set when the choice lives in the page's own route instead of a `state.` parameter. */
  route?: { value: string; select: (option: string) => void };
};
export type LabAction = {
  kind: "action";
  section: string;
  key: string;
  label: string;
  title?: string | undefined;
  run: () => void;
};
export type LabReadoutRow = {
  label: string;
  value: string;
  tone?: "neutral" | "up" | "down" | "muted" | undefined;
};
export type LabReadout = {
  kind: "readout";
  section: string;
  key: string;
  label: string;
  rows: readonly LabReadoutRow[];
  note?: string | undefined;
};
export type LabControl = LabChoice | LabAction | LabReadout;

/** False for a panel that stays mounted behind another tab, so its controls leave the inspector. */
export const LabActiveContext = createContext(true);

const listeners = new Set<() => void>();
let registrations: { token: object; control: LabControl; visible: boolean }[] = [];
let controls: LabControl[] = [];

function emit() {
  const seen = new Set<string>();
  controls = registrations
    .filter((r) => r.visible)
    .map((r) => r.control)
    .filter((c) => {
      const id = c.section + "/" + c.key;
      if (seen.has(id)) return false;
      seen.add(id);
      return true;
    });
  for (const listener of listeners) listener();
}
export function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}
window.addEventListener("popstate", () => {
  for (const listener of listeners) listener();
});

const param = (section: string, key: string) =>
  "state." + section.toLowerCase().replaceAll(" ", "-") + "." + key;

export function readChoice(section: string, key: string, fallback: string) {
  return new URLSearchParams(location.search).get(param(section, key)) ?? fallback;
}
export function writeChoice(choice: LabChoice, value: string) {
  const url = new URL(location.href);
  if (value === choice.fallback) url.searchParams.delete(param(choice.section, choice.key));
  else url.searchParams.set(param(choice.section, choice.key), value);
  history.replaceState(history.state, "", url);
  for (const listener of listeners) listener();
}
export function resetChoices() {
  const url = new URL(location.href);
  for (const key of [...url.searchParams.keys()])
    if (key.startsWith("state.")) url.searchParams.delete(key);
  history.replaceState(history.state, "", url);
  for (const listener of listeners) listener();
}

function useRegistration(control: LabControl, id: string, visible = true) {
  const active = useContext(LabActiveContext);
  const latest = useRef(control);
  const tokenRef = useRef<object | null>(null);
  latest.current = control;
  // Registers this control with the inspector's external store while the panel is shown
  useEffect(() => {
    if (!active) {
      if (tokenRef.current) {
        registrations = registrations.filter((r) => r.token !== tokenRef.current);
        tokenRef.current = null;
        emit();
      }
      return;
    }
    const current = latest.current;
    const entry: LabControl =
      current.kind === "action"
        ? { ...current, run: () => (latest.current as LabAction).run() }
        : current.kind === "choice" && current.route
          ? {
              ...current,
              route: {
                value: current.route.value,
                select: (option) => (latest.current as LabChoice).route?.select(option),
              },
            }
          : current;
    if (!tokenRef.current) {
      tokenRef.current = {};
      registrations = [...registrations, { token: tokenRef.current, control: entry, visible }];
    } else {
      const token = tokenRef.current;
      registrations = registrations.map((r) => (r.token === token ? { token, control: entry, visible } : r));
    }
    emit();
  }, [active, id, visible]);
  // Removes this control on unmount
  useEffect(() => {
    return () => {
      if (tokenRef.current) {
        registrations = registrations.filter((r) => r.token !== tokenRef.current);
        tokenRef.current = null;
        emit();
      }
    };
  }, []);
}

/** A fixture state the inspector can switch; returns its current value. */
export function useLabChoice(
  section: string,
  key: string,
  label: string,
  options: readonly string[],
  fallback = options[0]!,
  visible = true,
) {
  useRegistration(
    { kind: "choice", section, key, label, options, fallback },
    [section, key, label, fallback, ...options].join("|"),
    visible,
  );
  return useSyncExternalStore(subscribe, () => readChoice(section, key, fallback));
}

/** States that are places in the page, such as an open item: the inspector shows and opens them. */
export function useLabRoute(
  section: string,
  key: string,
  label: string,
  options: readonly string[],
  value: string,
  select: (option: string) => void,
) {
  useRegistration(
    { kind: "choice", section, key, label, options, fallback: "", route: { value, select } },
    [section, key, label, value, ...options].join("|"),
  );
}

/** A one-off button in the inspector, such as Reset. */
export function useLabAction(section: string, key: string, label: string, run: () => void, title?: string) {
  useRegistration({ kind: "action", section, key, label, title, run }, [section, key, label].join("|"));
}

/** A read-only key/value readout in the inspector, updated in place to keep control order stable. */
export function useLabReadout(
  section: string,
  key: string,
  label: string,
  rows: readonly LabReadoutRow[],
  note?: string,
) {
  const active = useContext(LabActiveContext);
  const tokenRef = useRef<object | null>(null);
  const signature = JSON.stringify([section, key, label, rows, note ?? null]);
  // Keeps the inspector's external store readout current while mounted
  useEffect(() => {
    if (!active) {
      if (tokenRef.current) {
        registrations = registrations.filter((r) => r.token !== tokenRef.current);
        tokenRef.current = null;
        emit();
      }
      return;
    }
    const control: LabReadout = { kind: "readout", section, key, label, rows, note };
    if (!tokenRef.current) {
      tokenRef.current = {};
      registrations = [...registrations, { token: tokenRef.current, control, visible: true }];
    } else {
      const token = tokenRef.current;
      registrations = registrations.map((r) => (r.token === token ? { token, control, visible: true } : r));
    }
    emit();
    // eslint-disable-next-line react-hooks/exhaustive-deps -- signature serializes all displayed fields
  }, [active, signature]);
  // Removes the readout on unmount
  useEffect(() => {
    return () => {
      if (tokenRef.current) {
        registrations = registrations.filter((r) => r.token !== tokenRef.current);
        tokenRef.current = null;
        emit();
      }
    };
  }, []);
}

export function useLabControls() {
  return useSyncExternalStore(subscribe, () => controls);
}
