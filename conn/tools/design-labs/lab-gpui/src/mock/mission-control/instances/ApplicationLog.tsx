// The end of an instance's application log. It grows while the instance is awake, until it is paused.
import { useEffect, useState } from "react";
import { Card, LogPane, PanelBarButton, useLabChoice } from "../shared";
import { logLine, type InstanceRecord } from "./fixture";

const MOST = 500;
const failures: Readonly<Record<string, string>> = {
  "not read": "The log could not be read: the node did not answer.",
  revoked: "Access to this log was revoked.",
};

export function ApplicationLog({ record, unavailable }: { record: InstanceRecord; unavailable: boolean }) {
  const choice = useLabChoice("Mission Control", "instanceLog", "Instance log", ["lines", "empty", "not read", "revoked"]);
  const [lines, setLines] = useState(record.log);
  /** The lines that stay in view while it is paused. */
  const [held, setHeld] = useState<readonly string[]>();
  const failure = failures[unavailable ? "not read" : choice];
  const grows = record.power === "Awake" && record.log.length > 0;
  // A new line every other second, as from an application in use
  useEffect(() => {
    if (!grows) return;
    const next = setInterval(() => setLines((now) => [...now, logLine(record, now.length)].slice(-MOST)), 2_400);
    return () => clearInterval(next);
  }, [grows, record.id]);
  const shown = choice === "empty" ? [] : (held ?? lines);
  return (
    <Card title="Application log" wide {...(!failure && shown.length > 0 && { count: `${shown.length} lines` })}>
      <LogPane
        label="Application log"
        lines={failure ? [] : shown}
        error={failure}
        empty="No log lines yet."
        actions={
          <>
            {grows && !failure && (
              <PanelBarButton
                icon={held ? "play" : "pause"}
                label={held ? "Resume log" : "Pause log"}
                aria-pressed={!!held}
                onClick={() => setHeld(held ? undefined : lines)}
              />
            )}
            <PanelBarButton icon="refresh" label="Reload" onClick={() => setHeld(undefined)} />
          </>
        }
      />
    </Card>
  );
}
