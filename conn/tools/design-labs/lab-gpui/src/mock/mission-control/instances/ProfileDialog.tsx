// What one request to an instance took, over the page: the result of its Profile action.
import { useEffect, useState } from "react";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import { Button, Dialog, Failed, Loading, Property, PropertyList, Status, useLabChoice } from "../shared";
import type { InstanceRecord } from "./fixture";

const TIMINGS = [
  ["DNS lookup", 2],
  ["Connect", 6],
  ["TLS handshake", 14],
  ["Time to first byte", 171],
  ["Download", 9],
] as const;

function resultOf(record: InstanceRecord, ok: boolean) {
  const url = `https://${record.domain}/`;
  const timings = ok ? TIMINGS : TIMINGS.map(([label, ms]) => [label, label === "Time to first byte" ? 4_812 : ms] as const);
  const duration = timings.reduce((sum, [, ms]) => sum + ms, 0);
  const status = ok ? 200 : 503;
  return {
    ok,
    url,
    status,
    duration,
    timings,
    output: [
      `GET ${url}`,
      `HTTP ${status} in ${duration} ms`,
      "",
      ...(ok
        ? ["Boot             31 ms", "Middleware       12 ms", "Controller       86 ms", "View             42 ms", "", "Queries: 7 in 23 ms, 0 repeated"]
        : ["The application did not answer before the proxy gave up."]),
    ].join("\n"),
  };
}
const duration = (ms: number) => (ms < 1_000 ? `${ms} ms` : `${(ms / 1_000).toFixed(1)} s`);

export function ProfileDialog({ record, name, onClose }: { record: InstanceRecord; name: string; onClose: () => void }) {
  const outcome = useLabChoice("Mission Control", "instanceProfile", "Instance profile", ["ok", "request fails", "not profiled", "loading"]);
  const [attempt, setAttempt] = useState(0);
  const [ready, setReady] = useState(false);
  const [copied, setCopied] = useState(false);
  // The request takes a moment
  useEffect(() => {
    setReady(false);
    const wait = setTimeout(() => setReady(true), 900);
    return () => clearTimeout(wait);
  }, [attempt]);
  const loading = !ready || outcome === "loading";
  const result = loading || outcome === "not profiled" ? undefined : resultOf(record, outcome === "ok");
  return (
    <Dialog
      wide
      title={`Profile ${name}`}
      onClose={onClose}
      actions={
        <>
          {result && (
            <Button icon={copied ? "check" : "copy"} onClick={async () => setCopied(await copyFeedText(result.output))}>
              {copied ? "Copied" : "Copy output"}
            </Button>
          )}
          <Button onClick={onClose}>Close</Button>
        </>
      }
    >
      <p className="mcx-instances-profile-note">Request timing breakdown returned by Orbit Hub.</p>
      {loading ? (
        <Loading label={`Profiling ${name}…`} />
      ) : !result ? (
        <Failed title="Profile failed" message="The node did not answer within 30 seconds." retry={() => setAttempt(attempt + 1)} />
      ) : (
        <div className="mcx-instances-profile">
          <h4>Summary</h4>
          <PropertyList>
            <Property icon="circle" label="Result">
              {result.ok ? "OK" : <Status state="failed">Failed</Status>}
            </Property>
            <Property icon="globe" label="URL">
              <span className="mc-cut">{result.url}</span>
            </Property>
            <Property icon="reply" label="HTTP status">
              {result.status}
            </Property>
            <Property icon="clock" label="Duration">
              {duration(result.duration)}
            </Property>
            {result.timings.map(([label, ms]) => (
              <Property key={label} icon="fast" label={label}>
                {duration(ms)}
              </Property>
            ))}
          </PropertyList>
          <h4>Output</h4>
          <pre className="panel-bar-scroller" tabIndex={0} aria-label="Output">
            {result.output}
          </pre>
        </div>
      )}
    </Dialog>
  );
}
