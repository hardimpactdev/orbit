// Text the user typed and did not send: a comment, or an edit of the title or description. While
// there is some, this page does not follow its tab to where another Mac went, which would lose it.
// Conn learns only whether there is any, never what it says.

import { useLayoutEffect } from "react";

const held = new Set<object>();
let tell: () => void = () => {};

/** Whether the page shows text that leaving would lose. */
export function holdsDraft(): boolean {
  return held.size > 0;
}

/**
 * Counts the calling component's text as a draft while `unsent`, until it goes with the component.
 * It counts from the render that shows it, however the text got there: typed, pasted or dictated.
 */
export function useUnsentDraft(unsent: boolean): void {
  useLayoutEffect(() => {
    if (!unsent) return;
    const draft = {};
    held.add(draft);
    if (held.size === 1) tell();
    return () => {
      held.delete(draft);
      if (held.size === 0) tell();
    };
  }, [unsent]);
}

/** Tells Conn again, as when it took this page over after an update and knows nothing of it. */
export function tellDrafts(): void {
  tell();
}

/** Reports whether there is a draft, now and whenever that changes. */
export function watchDrafts(report: (unsent: boolean) => void): () => void {
  tell = () => report(holdsDraft());
  tell();
  return () => {
    tell = () => {};
  };
}
