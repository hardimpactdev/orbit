import { createContext, useContext, useLayoutEffect, useRef } from "react";
import type { Trail } from "../../MissionControlBreadcrumb";

/** Where a detail page says where it is, for the shell's bar in a narrow panel. */
export const TrailContext = createContext<(trail: Trail | undefined) => void>(() => {});

export function useTrail({ list, current, via, onBack }: Trail) {
  const publish = useContext(TrailContext);
  // The callbacks are new with every render; the bar calls the newest ones.
  const latest = useRef({ onBack, via });
  latest.current = { onBack, via };
  useLayoutEffect(() => {
    publish({
      list,
      current,
      onBack: () => latest.current.onBack(),
      ...(latest.current.via && {
        via: { ...latest.current.via, onOpen: () => latest.current.via!.onOpen() },
      }),
    });
    return () => publish(undefined);
  }, [publish, list, current, via?.label]);
}
