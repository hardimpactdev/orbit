// An instance's queue: how much waits and failed, then the jobs themselves, one state at a time.
import { useState } from "react";
import { Card, PanelBarButton, PanelBarGroup, Property, PropertyList, Status, Table, type Column } from "../shared";
import type { Job, Queue } from "./fixture";
import { Scroller } from "./Scroller";

export function QueueCards({ queue }: { queue: Queue }) {
  const [state, setState] = useState<"pending" | "failed">("pending");
  const failed = state === "failed";
  const columns: Column<Job>[] = [
    { key: "job", label: "Job", flex: true, cell: (job) => job.name, sort: (job) => job.name },
    { key: "queue", label: "Queue", cell: (job) => job.queue, sort: (job) => job.queue, muted: true },
    ...(failed
      ? [{ key: "exception", label: "Exception", flex: true, cell: (job: Job) => job.exception ?? "—", sort: (job: Job) => job.exception ?? "", from: 640, muted: true }]
      : []),
    { key: "at", label: failed ? "Failed" : "Pushed", cell: (job) => job.at, sort: (job) => job.at, align: "end", muted: true },
  ];
  return (
    <>
      <Card title="Queue">
        <PropertyList>
          <Property icon="clock" label="Pending">
            {queue.totals.pending}
          </Property>
          <Property icon="error-circle" label="Failed">
            {queue.totals.failed ? <Status state="failed">{queue.totals.failed}</Status> : 0}
          </Property>
          {queue.queues.map((entry) => (
            <Property key={entry.name} icon="layers" label={`Queue ${entry.name}`}>
              {entry.length} {entry.length === 1 ? "job" : "jobs"}
            </Property>
          ))}
        </PropertyList>
      </Card>
      <Card
        title="Jobs"
        actions={
          <PanelBarGroup role="group" aria-label="Job state">
            <PanelBarButton label={`Pending ${queue.totals.pending}`} aria-pressed={!failed} onClick={() => setState("pending")}>
              Pending <small>{queue.totals.pending}</small>
            </PanelBarButton>
            <PanelBarButton label={`Failed ${queue.totals.failed}`} aria-pressed={failed} onClick={() => setState("failed")}>
              Failed <small className={queue.totals.failed ? "mcx-instances-failed" : undefined}>{queue.totals.failed}</small>
            </PanelBarButton>
          </PanelBarGroup>
        }
      >
        <Scroller>
          <Table
            key={state}
            label="Jobs"
            columns={columns}
            rows={queue[state]}
            rowId={(job) => job.id}
            detail={(job) => job.exception && <span data-tip={job.exception}>{job.exception}</span>}
            empty={`No ${state} jobs.`}
          />
        </Scroller>
      </Card>
    </>
  );
}
