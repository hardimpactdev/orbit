// Text the user typed and did not send: a comment, or an edit of the title or description. While
// there is some, Conn does not take this page to where another Mac went, which would lose it. Conn
// learns only whether there is any, never what it says.

import { useEffect } from "react";

const held = new Set<object>();
let changed: () => void = () => {};
let repeat: () => void = () => {};

/** Counts the calling component's text as a draft while `unsent`, until it goes with the component. */
export function useUnsentDraft(unsent: boolean): void {
  useEffect(() => {
    if (!unsent) return;
    const draft = {};
    held.add(draft);
    changed();
    return () => {
      held.delete(draft);
      changed();
    };
  }, [unsent]);
}

/** Tells a Conn that took this page over, as after an update, of the draft it holds. */
export function repeatDraft(): void {
  repeat();
}

/** How long after the last key Conn is told that nothing was drafted. */
const SETTLE_MS = 300;

/**
 * Reports whether there is a draft, whenever that changes. Conn sees keys pressed anywhere in the
 * page and takes them for a draft, so keys that made none, as in a search field, are reported too.
 */
export function watchDrafts(report: (unsent: boolean) => void): () => void {
  let told = false;
  let settle: ReturnType<typeof setTimeout> | undefined;
  const tell = () => {
    told = held.size > 0;
    report(told);
  };
  const onKey = () => {
    clearTimeout(settle);
    settle = setTimeout(() => {
      if (held.size === 0) tell();
    }, SETTLE_MS);
  };
  changed = () => {
    if (held.size > 0 !== told) tell();
  };
  repeat = () => {
    if (held.size > 0) tell();
  };
  changed();
  document.addEventListener("keydown", onKey, true);
  return () => {
    clearTimeout(settle);
    changed = () => {};
    repeat = () => {};
    document.removeEventListener("keydown", onKey, true);
  };
}
