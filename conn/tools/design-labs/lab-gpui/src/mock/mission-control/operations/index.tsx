// The Operations page: every order Hub gave a node, newest first, and one with its steps, output and result.
import { useEffect, useRef, useState } from "react";
import { More } from "../../MissionControlProperties";
import { ago, Copied, duration, matches, now, orderBy, RecordLog, Unread, useNow, useOutcome, utc } from "../processes/workload";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { operationRow } from "../recording/operations";
import { Recording } from "../recording/Recording";
import {
  Card,
  Cards,
  Detail,
  DetailNotice,
  Dialog,
  EmptyState,
  Failed,
  Filter,
  InlineIconButton,
  Loading,
  Missing,
  Nothing,
  Page,
  PanelBarButton,
  PanelBarGroup,
  Property,
  PropertyLink,
  PropertyList,
  Row,
  Rows,
  StateIcon,
  Status,
  Table,
  useLabChoice,
  useLabRoute,
  type Column,
  type Order,
  type PageProps,
  type StateName,
} from "../shared";
import {
  EXAMPLES,
  isActive,
  isFailed,
  isTurn,
  logOf,
  NEXT,
  OPERATIONS,
  operationsIn,
  targetName,
  targetView,
  titleOf,
  type Operation,
  type Step,
  type StepStatus,
} from "./fixture";
import "./operations.css";

const capital = (word: string) => word[0]!.toUpperCase() + word.slice(1);
const ICONS: Readonly<Record<StepStatus, StateName>> = {
  queued: "waiting",
  pending: "waiting",
  running: "running",
  succeeded: "passed",
  failed: "failed",
  interrupted: "failed",
  cancelled: "skipped",
  skipped: "skipped",
};
/** Only what runs or went wrong has an icon beside its word. */
const OperationState = ({ operation }: { operation: Operation }) => (
  <Status {...(operation.status === "running" || isFailed(operation) ? { state: ICONS[operation.status] } : {})}>
    {operation.cancelRequested && isActive(operation) ? "Canceling" : capital(operation.status)}
  </Status>
);
const tookOf = (operation: Operation, at: number) => (operation.finished ?? at) - (operation.started ?? operation.created);
const stepOf = (operation: Operation) =>
  isActive(operation)
    ? operation.currentStep
    : isFailed(operation)
      ? [operation.failedStep, operation.errorCode].filter(Boolean).join(" · ")
      : undefined;

/** The states a list can be narrowed to, as the page's address has them in `section`. */
const STATES: Readonly<Record<string, (operation: Operation) => boolean>> = {
  Active: isActive,
  Succeeded: ({ status }) => status === "succeeded",
  Failed: isFailed,
  Cancelled: ({ status }) => status === "cancelled",
};
const stateNamed = (section: string) => Object.keys(STATES).find((name) => name.toLowerCase() === section) ?? "";

const NEWEST: Order = { key: "started", descending: true };
/** Today, Yesterday, December 27. */
function dayOf({ created }: Operation, at: number) {
  const day = (time: number) => Math.floor(time / 86_400_000);
  const back = day(at) - day(created);
  if (back < 2) return back ? "Yesterday" : "Today";
  return new Date(created).toLocaleDateString("en-US", { month: "long", day: "numeric", timeZone: "UTC" });
}

function OperationList({
  operations,
  open,
  cancel,
  links,
}: Pick<PageProps, "open"> & { operations: readonly Operation[]; cancel: (id: number) => void; links: ReturnType<typeof useLinks<Operation>>["list"] }) {
  const [order, setOrder] = useState<Order>(NEWEST);
  const at = useNow(operations.some(isActive));
  const columns: readonly Column<Operation>[] = [
    { key: "id", label: "Operation", width: "112px", cell: ({ id }) => id, sort: ({ id }) => id },
    { key: "kind", label: "Kind", width: "160px", from: 780, cell: ({ kind }) => kind, sort: ({ kind }) => kind },
    { key: "target", label: "Target", width: "19%", from: 780, cell: ({ target }) => targetName(target), sort: ({ target }) => targetName(target) },
    {
      key: "status",
      label: "Status",
      width: "132px",
      sort: ({ status }) => status,
      cell: (operation) => (
        <span className="mcx-operations-status">
          <OperationState operation={operation} />
          {isActive(operation) && !operation.cancelRequested && (
            <InlineIconButton icon="stop" label="Cancel" onClick={() => cancel(operation.id)} />
          )}
        </span>
      ),
    },
    { key: "step", label: "Step / Error", from: 780, muted: true, cell: (operation) => stepOf(operation) || "—" },
    {
      key: "duration",
      label: "Duration",
      width: "96px",
      from: 780,
      align: "end",
      cell: (operation) => duration(tookOf(operation, at)),
      sort: (operation) => tookOf(operation, at),
    },
    {
      key: "started",
      label: "Started",
      width: "104px",
      from: 780,
      align: "end",
      muted: true,
      cell: ({ started, created }) => ago(started ?? created, at),
      sort: ({ started, created }) => started ?? created,
    },
  ];
  // In the order of time the days are cards of their own; in any other order all days are one list
  const inTime = order.key === "started" || order.key === "id";
  const groups = new Map<string, Operation[]>();
  for (const operation of operations) {
    const name = inTime ? dayOf(operation, at) : "All days";
    groups.set(name, [...(groups.get(name) ?? []), operation]);
  }
  const days = [...groups];
  if (inTime && !order.descending) days.reverse();
  return (
    <div className="mcx-processes-list mcx-operations-list">
      <Cards>
        {days.map(([name, rows]) => (
          <Card key={name} title={name} count={rows.length}>
            <Table
              label={`Operations, ${name}`}
              roomy
              {...links}
              rows={rows}
              rowId={({ id }) => String(id)}
              onOpen={({ id }) => open({ item: String(id) })}
              columns={columns}
              order={order}
              onOrder={(next) => setOrder(orderBy(next, order, ["id", "duration", "started"]))}
              detail={(operation) =>
                [operation.kind, targetName(operation.target), stepOf(operation), duration(tookOf(operation, at)), ago(operation.started ?? operation.created, at)]
                  .filter(Boolean)
                  .join(" · ")
              }
            />
          </Card>
        ))}
      </Cards>
    </div>
  );
}

/** The steps, as a task's checks: what each came to, how long it took and what went wrong. */
function Steps({ steps, active }: { steps: readonly Step[]; active: boolean }) {
  const at = useNow(active);
  if (!steps.length) return <Nothing>{active ? "Waiting for step updates…" : "No steps recorded."}</Nothing>;
  return (
    <Rows label="Steps">
      {steps.map((step) => (
        <Row
          key={step.name}
          icon={<StateIcon state={ICONS[step.status]} label={capital(step.status)} />}
          title={step.name}
          detail={step.status !== "succeeded" && step.status !== "pending" && capital(step.status)}
          note={
            step.error && (
              <span className="mcx-operations-bad">
                {step.errorCode && `[${step.errorCode}] `}
                {step.error}
              </span>
            )
          }
          end={
            step.started !== undefined && (
              <time data-tip={`Started ${utc(step.started)}`}>{duration((step.finished ?? at) - step.started)}</time>
            )
          }
        />
      ))}
    </Rows>
  );
}

const Data = ({ title, values, wide }: { title: string; values: Readonly<Record<string, string>>; wide: boolean }) => (
  <Card title={title} count={Object.keys(values).length} wide={wide}>
    <div className="mcx-operations-data">
      <PropertyList>
        {Object.entries(values).map(([name, value]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>
              <Copied value={value} label={name} mono />
            </dd>
          </div>
        ))}
      </PropertyList>
    </div>
  </Card>
);

function OperationPage({
  operation,
  partly,
  section,
  open,
  cancel,
}: Pick<PageProps, "section" | "open"> & {
  operation: Operation;
  /** Only what the list knows could be read, not its steps and result. */
  partly: boolean;
  cancel: (id: number) => void;
}) {
  const outcome = useOutcome();
  const [asks, setAsks] = useState(false);
  const active = isActive(operation);
  const at = useNow(active);
  const { target, input, result } = operation;
  const view = targetView(target);
  const step = operation.failedStep ?? operation.currentStep;
  const steps: readonly Step[] = !partly
    ? operation.steps
    : step
      ? [{ name: step, status: operation.status, started: operation.started, finished: operation.finished, errorCode: operation.errorCode, error: operation.error }]
      : [];
  const done = steps.filter(({ status }) => status === "succeeded").length;
  return (
    <>
      <Detail
        list="Operations"
        current={`#${operation.id}`}
        onBack={() => open({})}
        title={
          <>
            {titleOf(operation)} <span className="mcx-operations-number">#{operation.id}</span>
          </>
        }
        actions={
          <PanelBarGroup>
            <PanelBarButton
              icon={outcome.busy ? "spinner" : "refresh"}
              label="Refresh operation"
              aria-busy={!!outcome.busy || undefined}
              disabled={!!outcome.busy}
              onClick={() => outcome.start("refresh", () => undefined)}
            />
            {active && (
              <PanelBarButton
                icon="stop"
                label={operation.cancelRequested ? "Canceling" : "Cancel operation"}
                disabled={!!operation.cancelRequested}
                onClick={() => setAsks(true)}
              />
            )}
          </PanelBarGroup>
        }
        notices={
          <>
            {(operation.error || operation.errorCode) && (
              <DetailNotice tone="error" lead={operation.failedStep ? `Failed at ${operation.failedStep}` : "Operation failed"}>
                {operation.error} {operation.errorCode && <span className="mc-quiet">({operation.errorCode})</span>}
              </DetailNotice>
            )}
            {partly && (
              <DetailNotice tone="question" lead={active ? "Not up to date." : "Not all of it could be loaded."}>
                The Hub did not answer in time. {active && "Trying again…"}
              </DetailNotice>
            )}
            {outcome.view}
          </>
        }
        properties={
          <PropertyList>
            <Property icon="circle-dot" label="Status">
              <OperationState operation={operation} />
              {operation.cancelRequested && active && <span className="mc-warn">Cancel requested</span>}
            </Property>
            <Property icon="tag" label="Kind">
              <Copied value={operation.kind} label="kind" mono />
            </Property>
            <Property icon="target" label="Target">
              {view ? (
                <PropertyLink onClick={() => open({ view, item: target.id })}>{targetName(target)}</PropertyLink>
              ) : (
                targetName(target)
              )}
            </Property>
            {step && (
              <Property icon="checklist" label={operation.failedStep ? "Failed step" : "Current step"}>
                <span className="mc-cut">{step}</span>
              </Property>
            )}
            <Property icon="user" label="Triggered by">
              {operation.triggeredBy}
              {operation.caller && <More>from {operation.caller}</More>}
            </Property>
            <Property icon="clock" label="Duration">
              <span className="mcx-processes-figure">{duration(tookOf(operation, at))}</span>
              <More tip={utc(operation.started ?? operation.created)}>
                {operation.started ? "started" : "queued"} {ago(operation.started ?? operation.created, at)}
              </More>
            </Property>
          </PropertyList>
        }
        tabs={[
          { id: "steps", label: "Steps", ...(steps.length > 0 && !partly && { count: done, of: steps.length }) },
          { id: "log", label: "Log" },
          { id: "details", label: "Details" },
        ]}
        section={section}
        onSection={(next) => open({ item: String(operation.id), section: next })}
      >
        {section === "log" ? (
          <RecordLog lines={logOf({ ...operation, steps })} next={NEXT[operation.kind]} live={active && !!operation.started && !operation.cancelRequested} />
        ) : section === "details" ? (
          <Cards columns>
            <Card label="Details" wide>
              <PropertyList>
                <Property icon="tag" label="Id">
                  <Copied value={String(operation.id)} label="id" />
                </Property>
                {operation.errorCode && (
                  <Property icon="warning" label="Error code">
                    <Copied value={operation.errorCode} label="error code" mono bad />
                  </Property>
                )}
                {operation.error && (
                  <Property icon="error-circle" label="Error">
                    <Copied value={operation.error} label="error" mono bad />
                  </Property>
                )}
                <Property icon="server" label="Caller">
                  {operation.caller ?? "—"}
                </Property>
                <Property icon="list" label="Sequence">
                  {operation.sequence}
                </Property>
                <Property icon="add" label="Created">
                  {utc(operation.created)}
                </Property>
                <Property icon="play" label="Started">
                  {utc(operation.started)}
                </Property>
                <Property icon="check" label="Finished">
                  {utc(operation.finished)}
                </Property>
              </PropertyList>
            </Card>
            {input && !partly && <Data title="Input" values={input} wide={!result} />}
            {result && !partly && <Data title="Result" values={result} wide={!input} />}
          </Cards>
        ) : (
          <Steps steps={steps} active={active} />
        )}
      </Detail>
      {asks && (
        <Dialog
          title={`Cancel operation #${operation.id}?`}
          confirm="Cancel operation"
          cancel="Keep running"
          destructive
          onClose={() => setAsks(false)}
          onSubmit={() => {
            setAsks(false);
            cancel(operation.id);
            outcome.start("cancel", () => `Requested cancellation for operation #${operation.id}.`);
          }}
        >
          {operation.kind} on {targetName(target)}.
        </Dialog>
      )}
    </>
  );
}

/** An operation that did what it was asked and stopped. */
const cancelled = (operation: Operation): Operation => ({
  ...operation,
  status: "cancelled",
  started: operation.started ?? now(),
  finished: now(),
  currentStep: undefined,
  steps: operation.steps.map((step) =>
    step.status === "running"
      ? { ...step, status: "cancelled", finished: now() }
      : step.status === "pending"
        ? { ...step, status: "skipped" }
        : step,
  ),
});

export default function OperationsPage({ item, section, sub, open }: PageProps) {
  const state = useLabChoice("Mission Control", "operationsState", "Operations", [
    "ready",
    "loading",
    "error",
    "empty",
    "partly unavailable",
  ]);
  useLabRoute(
    "Mission Control",
    "operation",
    "Operation",
    Object.keys(EXAMPLES),
    Object.keys(EXAMPLES).find((name) => EXAMPLES[name] === item) ?? "",
    (name) => open({ item: EXAMPLES[name]! }),
  );
  const [all, setOperations] = useState(OPERATIONS);
  const fleet = useFleet();
  const operations = operationsIn(all, fleet.scene);
  const opening = useRowState(fleet, "operations", "Operations");
  const links = useLinks((operation: Operation) => `kind:${operation.kind}`);
  const [search, setSearch] = useState("");
  const [kind, setKind] = useState("");
  const [turns, setTurns] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [failed, setFailed] = useState(true);
  const timers = useRef<number[]>([]);
  useEffect(() => () => timers.current.forEach(clearTimeout), []);
  const later = (ms: number, run: () => void) => timers.current.push(window.setTimeout(run, ms));
  const change = (id: number, to: (operation: Operation) => Operation) =>
    setOperations((before) => before.map((operation) => (operation.id === id ? to(operation) : operation)));
  const cancel = (id: number) => {
    change(id, (operation) => ({ ...operation, cancelRequested: true }));
    later(3200, () => change(id, cancelled));
  };

  if (item && (state === "loading" || (state === "error" && failed)))
    return <Unread list="Operations" what="Operation" loading={state === "loading"} retry={() => setFailed(false)} onBack={() => open({})} />;
  if (item) {
    const operation = operations.find(({ id }) => String(id) === item);
    return operation ? (
      <OperationPage
        key={item}
        operation={operation}
        partly={state === "partly unavailable"}
        section={section}
        open={open}
        cancel={cancel}
      />
    ) : (
      <Missing list="Operations" current={`#${item}`} onBack={() => open({})}>
        This operation is not there any more.
      </Missing>
    );
  }

  // `sub` is a target, `instance:relay-production`: a record's page can link to its own operations
  const target = operations.find((operation) => `${operation.target.type}:${operation.target.id}` === sub)?.target;
  const known = operations.filter(
    (operation) => (turns || !isTurn(operation)) && (!sub || `${operation.target.type}:${operation.target.id}` === sub),
  );
  const status = stateNamed(section);
  const count = (name: string) => known.filter(STATES[name]!).length;
  const shown = known.filter(
    (operation) =>
      (!status || STATES[status]!(operation)) &&
      (!kind || operation.kind === kind) &&
      matches(
        search,
        String(operation.id),
        operation.kind,
        operation.status,
        operation.currentStep,
        operation.failedStep,
        targetName(operation.target),
        operation.triggeredBy,
        operation.caller,
        operation.errorCode,
        operation.error,
      ),
  );
  const go = (next: string, on = sub) => open({ section: next.toLowerCase(), sub: on });
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Operations" title={<span aria-hidden="true">Operations</span>}>
        {state === "empty" ? (
          <EmptyState icon="fast" title="No operations">
            What Orbit does on a node shows here, from the moment it starts.
          </EmptyState>
        ) : (
          <Failed title="Operations not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  return (
    <Page
      label="Operations"
      period={<PeriodFilter />}
      rows={
        <Recording
          history={fleet.history}
          tracks={[operationRow(fleet, kind, setKind)]}
          open={open}
          waiting={loading}
          notes={opening.notes}
          {...links.rows}
          {...(kind && !links.rows.marked && { marked: [`kind:${kind}`] })}
        />
      }
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          {target && (
            <Filter label="Target" icon="target" value={targetName(target)} options={[targetName(target)]} onChange={(next) => next || go(status, "")} />
          )}
          <Filter
            label="Status"
            icon="circle-dot"
            value={status}
            options={Object.keys(STATES).filter((name) => name !== "Cancelled" || name === status || count(name) > 0)}
            counts={Object.fromEntries(Object.keys(STATES).map((name) => [name, count(name)]))}
            onChange={(next) => go(next)}
          />
          <Filter
            label="Kind"
            icon="tag"
            value={kind}
            all="All kinds"
            find="Find a kind"
            options={[...new Set(known.map((operation) => operation.kind))].sort()}
            onChange={setKind}
          />
        </>
      }
      actions={
        <>
          <PanelBarButton icon="agent" label={turns ? "Hide task turns" : "Show task turns"} aria-pressed={turns} onClick={() => setTurns(!turns)} />
          <PanelBarButton
            icon={refreshing ? "spinner" : "refresh"}
            label="Refresh operations"
            aria-busy={refreshing || undefined}
            disabled={refreshing}
            onClick={() => {
              setRefreshing(true);
              later(800, () => setRefreshing(false));
            }}
          />
        </>
      }
    >
      {loading ? (
        <Loading label="Loading operations…" />
      ) : state === "error" && failed ? (
        <Failed title="Operations not loaded" message="The Hub did not answer in time." retry={() => setFailed(false)} />
      ) : shown.length === 0 ? (
        <Nothing>No operation matches.</Nothing>
      ) : (
        <OperationList operations={shown} open={open} cancel={cancel} links={links.list} />
      )}
    </Page>
  );
}
