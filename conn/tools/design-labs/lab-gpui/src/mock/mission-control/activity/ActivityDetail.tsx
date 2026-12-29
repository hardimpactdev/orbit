// One record of the Activity page, and what was stored with it.
import { useEffect, useState, type ReactNode } from "react";
import {
  Card,
  Copy,
  Detail,
  DetailNotice,
  Failed,
  Loading,
  nodeById,
  PanelBarButton,
  PanelBarGroup,
  Property,
  PropertyLink,
  PropertyList,
  type PageProps,
} from "../shared";
import { duration, utc } from "../processes/workload";
import { flatten, NONE, type Activity } from "./fixture";
import { ActivityState } from "./index";

export function ActivityDetail({ activity, state, open }: { activity: Activity; state: string; open: PageProps["open"] }) {
  const [busy, setBusy] = useState(false);
  // A refresh that has nothing new to tell
  useEffect(() => {
    if (!busy) return;
    const timer = setTimeout(() => setBusy(false), 700);
    return () => clearTimeout(timer);
  }, [busy]);
  const place = { list: "Activity", onBack: () => open({}) };
  if (state === "loading" || state === "error")
    return (
      <Detail {...place} current={`Activity ${activity.id}`} title={`Activity ${activity.id}`}>
        {state === "loading" ? (
          <Loading label="Loading activity…" />
        ) : (
          <Failed title="Activity not loaded" message="The Hub did not answer in time (hub.timeout)." retry={() => setBusy(true)} />
        )}
      </Detail>
    );

  const node = (id: string | undefined): ReactNode => {
    if (!id) return undefined;
    return nodeById(id) ? <PropertyLink onClick={() => open({ view: "nodes", item: id })}>{id}</PropertyLink> : id;
  };
  const stored = flatten(activity.properties);
  return (
    <Detail
      {...place}
      current={activity.command}
      title={
        <span className="mcx-activity-title">
          {activity.command} <Copy value={activity.command} label="Copy command" />
        </span>
      }
      actions={
        <PanelBarGroup>
          <PanelBarButton icon="refresh" label="Refresh activity" aria-busy={busy || undefined} disabled={busy} onClick={() => setBusy(true)} />
        </PanelBarGroup>
      }
      notices={
        <>
          {activity.message && (
            <DetailNotice tone="error" lead="Failed.">
              {activity.message}
            </DetailNotice>
          )}
          {state === "refresh failed" && (
            <DetailNotice tone="error" lead="Not refreshed.">
              The Hub did not answer in time (hub.timeout).
            </DetailNotice>
          )}
        </>
      }
      properties={
        <PropertyList>
          <Value icon="tag" label="Id" copy={String(activity.id)} />
          <Value icon="circle-dot" label="Status">
            <ActivityState status={activity.status} />
          </Value>
          <Value icon="scheduled" label="Time">
            {utc(activity.at)}
          </Value>
          <Value icon="clock" label="Duration">
            {activity.duration !== undefined && duration(activity.duration)}
          </Value>
          <Value icon="server" label="Caller">
            {node(activity.caller)}
          </Value>
          <Value icon="globe" label="Caller address" copy={activity.address} mono />
          <Value icon="target" label="Target">
            {node(activity.target)}
          </Value>
          <Value icon="error-circle" label="Error" copy={activity.error} mono />
          <Value icon="fast" label="Operation">
            {activity.operation && (
              <PropertyLink onClick={() => open({ view: "operations", item: String(activity.operation) })}>
                #{activity.operation}
              </PropertyLink>
            )}
          </Value>
          <Value icon="terminal" label="Exit code">
            {activity.exitCode}
          </Value>
          <Value icon="package" label="Subject">
            {activity.subject}
          </Value>
          <Value icon="link" label="Request" copy={activity.request} mono />
        </PropertyList>
      }
    >
      <div className="mcx-activity-stored">
        <Card title="Properties" count={stored.length}>
          <dl className="mcx-activity-values">
            {stored.map(({ key, value }) => (
              <div key={key}>
                <dt>{key}</dt>
                <dd>
                  <span>{value}</span>
                  {value !== NONE && <Copy value={value} label={`Copy ${key}`} />}
                </dd>
              </div>
            ))}
          </dl>
        </Card>
      </div>
    </Detail>
  );
}

/** A property that is left out while it has no value. With `copy` that is its value, and it can be copied. */
function Value({ icon, label, copy, mono, children = copy }: { icon: string; label: string; copy?: string | undefined; mono?: boolean; children?: ReactNode }) {
  if (children === undefined || children === false) return null;
  return (
    <Property icon={icon} label={label}>
      {mono ? <span className="mc-cut mcx-activity-mono">{children}</span> : children}
      {copy && <Copy value={copy} label={`Copy ${label.toLowerCase()}`} />}
    </Property>
  );
}
