// A CI node: what holds its places, how full it is, and its runners.
import {
  Card,
  InlineIconButton,
  Meter,
  nodeById,
  Status,
  Table,
  type PageProps,
  healthState,
  stateOf,
} from "../shared";
import { JOBS, type CiNode, type Runner } from "./fixture";
import { duration } from "./words";

const PLACES = { job: "runner job", proof: "proof copy", free: "free" } as const;
type Place = keyof typeof PLACES;

const Cell = ({ holds }: { holds: Place }) => <i className="mcx-runners-place" data-holds={holds} />;

/** What the cells of a node's places mean. */
export const PlacesLegend = () => (
  <p className="mcx-runners-legend" aria-hidden="true">
    {(Object.keys(PLACES) as Place[]).map((place) => (
      <span key={place}>
        <Cell holds={place} />
        {PLACES[place]}
      </span>
    ))}
  </p>
);

const jobOf = (runner: Runner) => JOBS.find((job) => job.state === "In progress" && job.runner === runner.name);
const currentJob = (runner: Runner) => {
  const job = jobOf(runner);
  return job ? `${job.repository} · ${job.workflow} · ${job.job}` : "—";
};

const gib = ({ used, total }: { used: number; total: number }) => `${used.toFixed(1)}/${total.toFixed(1)} GiB`;

export function CiNodeCard({
  node,
  stale,
  metrics = true,
  open,
}: {
  node: CiNode;
  /** What is missing or old in what the node last said. */
  stale?: string | undefined;
  /** Without them the node has not said how full it is. */
  metrics?: boolean;
  open: PageProps["open"];
}) {
  const name = nodeById(node.id)!.name;
  const jobs = node.runners.filter((runner) => runner.state === "Busy").length;
  const free = node.places - jobs - node.proofs.length;
  const cells: Place[] = [
    ...Array<Place>(jobs).fill("job"),
    ...Array<Place>(node.proofs.length).fill("proof"),
    ...Array<Place>(free).fill("free"),
  ];
  const reading = `${jobs + node.proofs.length}/${node.places} used · ${free} free`;
  return (
    <Card
      title={name}
      actions={
        <>
          {stale && <Status state="attention">{stale}</Status>}
          <InlineIconButton icon="arrow-up-right" label={`Open ${name}`} onClick={() => open({ view: "nodes", item: node.id })} />
        </>
      }
    >
      <dl className="mcx-runners-usage">
        <dt>Places</dt>
        <dd>
          <span className="mcx-runners-places" role="img" aria-label={`Places: ${reading}`}>
            {cells.map((holds, index) => (
              <Cell key={index} holds={holds} />
            ))}
          </span>
          <span className="mcx-runners-reading">{reading}</span>
        </dd>
        {metrics ? (
          <>
            <dt>CPU</dt>
            <dd>
              <Meter ratio={node.cpu / 100} reading={`${node.cpu.toFixed(1)}% pressure`} />
            </dd>
            <dt>Memory</dt>
            <dd>
              <Meter ratio={node.memory.used / node.memory.total} reading={gib(node.memory)} />
            </dd>
            <dt>Disk</dt>
            <dd>
              <Meter ratio={node.disk.used / node.disk.total} reading={gib(node.disk)} warn={0.8} bad={0.9} />
            </dd>
          </>
        ) : (
          <dd className="mcx-runners-none">No metrics snapshot yet.</dd>
        )}
        {node.proofs.length > 0 && (
          <>
            <dt>Proof</dt>
            <dd>{node.proofs.join(", ")}</dd>
          </>
        )}
      </dl>
      <Table
        label={`${name} runners`}
        rows={node.runners}
        rowId={(runner) => runner.name}
        empty="No runner state."
        detail={(runner) => jobOf(runner) && `${duration(jobOf(runner)!.since)} · ${currentJob(runner)}`}
        columns={[
          { key: "runner", label: "Runner", flex: true, cell: (runner) => runner.name },
          {
            key: "state",
            label: "State",
            cell: (runner) => (
              <Status state={runner.state === "Stopped" ? healthState("broken") : stateOf(runner.state)}>{runner.state}</Status>
            ),
          },
          { key: "version", label: "Version", cell: (runner) => runner.version, muted: true, from: 320 },
          { key: "job", label: "Current job", flex: true, cell: currentJob, muted: true, from: 640 },
          {
            key: "since",
            label: "Since",
            align: "end",
            cell: (runner) => (jobOf(runner) ? duration(jobOf(runner)!.since) : ""),
            muted: true,
            from: 640,
          },
        ]}
      />
    </Card>
  );
}
