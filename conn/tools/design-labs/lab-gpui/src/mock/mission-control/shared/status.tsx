// A state in words. A normal state is grey; only a problem colours its words. Which is which: `health.ts`.
import type { ReactNode } from "react";
import { StateIcon, toneOf, type StateName } from "../../StateIcon";
import "./shared.css";

export function Status({ state, children }: { state?: StateName | undefined; children: ReactNode }) {
  return (
    <span className="mcx-status" data-state-tone={state && toneOf(state)}>
      {state && <StateIcon state={state} />}
      <span>{children}</span>
    </span>
  );
}
