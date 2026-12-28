// Mission Control is live, and does not say so. This shows only while it is not.
import { createContext, useContext, useId, type CSSProperties } from "react";
import { Button } from "./Button";
import "./Menu.css";
import "./MissionControlConnection.css";

export const CONNECTIONS = ["live", "reconnecting", "offline"] as const;
export type Connection = (typeof CONNECTIONS)[number];
export interface ConnectionState {
  readonly now: Connection;
  readonly retry: () => void;
}
/** Live, unless Mission Control says otherwise: the board and the overview also stand outside of it. */
export const ConnectionContext = createContext<ConnectionState>({ now: "live", retry: () => {} });

const says = {
  reconnecting: {
    words: "Reconnecting",
    detail: "The connection to Orbit was lost a moment ago. This page catches up by itself once it is back.",
  },
  offline: {
    words: "Offline · 2m old",
    detail: "Orbit has not answered for 2 minutes. You see what was known then. This page catches up by itself.",
  },
} as const;

/** At the right end of the page's top bar. */
export function ConnectionStatus() {
  const { now, retry } = useContext(ConnectionContext);
  const id = useId();
  if (now === "live") return null;
  const anchor = { "--connection": `--connection-${id.replace(/[^\w-]/g, "")}` } as CSSProperties;
  return (
    <span className="mc-connection" role="status" style={anchor}>
      <Button icon="warning" aria-haspopup="dialog" popoverTarget={id}>
        {says[now].words}
      </Button>
      <div id={id} popover="auto" role="dialog" aria-label="Connection" className="lab-menu mc-connection-detail" data-align="end">
        <p>{says[now].detail}</p>
        <Button onClick={retry}>Try again now</Button>
      </div>
    </span>
  );
}
