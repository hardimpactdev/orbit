// The Operations page: every order Hub gave a node, newest first, and one with its steps, output and result.
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { shortName } from "../../generatedName";
import { More } from "../../MissionControlProperties";
import { ago, Copied, duration, matches, Moment, now, orderBy, RecordLog, Unread, useNow, useOutcome, utc } from "../processes/workload";
import { PERIODS } from "../recording/clock";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { Findings, ListEnd, NarrowedCount, NarrowedTo, OnlyFilter, shortMoment, usePages } from "../recording/Narrowed";
import { about, operationRows, operationSummary, overdueIn, tookOf, type Choice, type Overdue } from "../recording/operations";
import { Recording } from "../recording/Recording";
import { beginOf, momentAt } from "../recording/summary";
import { count, moment, seconds } from "../recording/words";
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
  Properties,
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
  targetName,
  targetView,
  titleOf,
  type Operation,
  type Step,
  type StepStatus,
} from "./fixture";
import { KEPT, operationsIn, slowed } from "./past";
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
const lasted = (operation: Operation, at: number) => duration(tookOf(operation, at) * 1000);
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

/** A target with the middle of a generated name left out. */
const targetShort = (target: Operation["target"]) => targetName(target).split("/").map(shortName).join("/");
const NEWEST: Order = { key: "started", descending: true };
const PAGE = 50;
/** What this page is of, and what the page beside it is of. */
const MEANING = "The long jobs that Orbit carries out. The commands that start them are in Activity.";
function OperationList({
  operations,
  overdue,
  search,
  open,
  cancel,
  links,
  order,
  onOrder,
  said,
  end,
  onBeyond,
}: Pick<PageProps, "open"> & {
  operations: readonly Operation[];
  overdue: readonly Overdue[];
  search: string;
  cancel: (id: number) => void;
  links: ReturnType<typeof useLinks<Operation>>["list"];
  order: Order;
  onOrder: (order: Order) => void;
  /** What it is narrowed to. */
  said: ReactNode;
  /** What it says when there is nothing more, and what shows still older ones. */
  end: string;
  onBeyond?: (() => void) | undefined;
}) {
  const box = useRef<HTMLDivElement>(null);
  const { loaded, more, older, load } = usePages(box, operations.length, PAGE);
  const shown = operations.slice(0, loaded).filter((operation) => finds(operation, search));
  const at = useNow(operations.some(isActive));
  const columns: readonly Column<Operation>[] = [
    { key: "id", label: "Operation", width: "112px", cell: ({ id }) => id, sort: ({ id }) => id },
    { key: "kind", label: "Kind", width: "160px", from: 780, cell: ({ kind }) => kind, sort: ({ kind }) => kind },
    { key: "target", label: "Target", flex: true, from: 780, cell: ({ target }) => <span data-tip={targetShort(target) === targetName(target) ? undefined : targetName(target)}>{targetShort(target)}</span>, sort: ({ target }) => targetName(target) },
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
    { key: "step", label: "Step / Error", flex: true, from: 780, cell: (operation) => stepOf(operation) || "—" },
    {
      key: "duration",
      label: "Duration",
      width: "96px",
      from: 780,
      align: "end",
      cell: (operation) => {
        const late = overdue.find((one) => one.operation.id === operation.id);
        return late ? <span className="mc-warn" data-tip={`Usually ${about(late.usual)}`}>{lasted(operation, at)}</span> : lasted(operation, at);
      },
      sort: (operation) => tookOf(operation, at),
    },
    {
      key: "started",
      label: "Started",
      width: "144px",
      from: 780,
      align: "end",
      cell: ({ started, created }) => <Moment time={started ?? created} now={at} />,
      sort: ({ started, created }) => started ?? created,
    },
  ];
  return (
    <>
      {said}
      <div ref={box} className="mcx-list">
        <Table
          label="Operations"
          {...links}
          rows={shown}
          rowId={({ id }) => String(id)}
          onOpen={({ id }) => open({ item: String(id) })}
          columns={columns}
          order={order}
          onOrder={onOrder}
          detail={(operation) =>
            // When it was comes first: a long line is cut at its end
            [moment(operation.started ?? operation.created, at), operation.kind, targetShort(operation.target), stepOf(operation), lasted(operation, at)]
              .filter(Boolean)
              .join(" · ")
          }
          empty="No operation matches."
        />
      </div>
      {(shown.length > 0 || onBeyond) && (
        <ListEnd older={older} what="operations" onMore={more ? load : onBeyond} {...(order.key === "duration" && more && { more: "Load more" })}>
          {count(shown.length)} shown{!more && ` · ${end}`} {MEANING}
        </ListEnd>
      )}
    </>
  );
}
const finds = (operation: Operation, search: string) =>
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
  );

/** What needs a look now: a job that should have ended long ago. Two at most, those that are furthest beyond. */
function StillRuns({ overdue, open }: Pick<PageProps, "open"> & { overdue: readonly Overdue[] }) {
  const at = useNow(true);
  return (
    <Findings state="attention">
      {overdue.slice(0, 2).map(({ operation, usual }) => (
        <span key={operation.id}>
          <button type="button" data-tip={`Opens operation ${operation.id}`} onClick={() => open({ item: String(operation.id) })}>
            {operation.kind} on {targetShort(operation.target)}
          </button>{" "}
          still runs after {seconds(Math.floor(tookOf(operation, at) / 60) * 60)}, usually it takes {about(usual)}.{" "}
        </span>
      ))}
    </Findings>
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
  usual,
  partly,
  section,
  open,
  cancel,
}: Pick<PageProps, "section" | "open"> & {
  operation: Operation;
  /** What its kind usually takes, in seconds, while it runs far beyond that. */
  usual: number | undefined;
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
        facts={
          <>
            <OperationState operation={operation} />
            {operation.cancelRequested && active && <span className="mc-warn">Cancel requested</span>}
            <span className="mcx-processes-figure" data-tip={utc(operation.started ?? operation.created)}>
              {lasted(operation, at)}, {operation.started ? "started" : "queued"} {ago(operation.started ?? operation.created, at)}
            </span>
            {usual !== undefined && active && <span className="mc-warn">Usually {about(usual)}</span>}
          </>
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
        tabs={[
          { id: "overview", label: "Overview" },
          { id: "log", label: "Log" },
        ]}
        section={section === "log" ? "log" : ""}
        onSection={(next) => open({ item: String(operation.id), section: next === "overview" ? "" : next })}
      >
        {section === "log" ? (
          <RecordLog lines={logOf({ ...operation, steps })} next={NEXT[operation.kind]} live={active && !!operation.started && !operation.cancelRequested} />
        ) : (
          <Cards columns>
            <Properties>
              <Property icon="tag" label="Kind">
                <Copied value={operation.kind} label="kind" mono />
              </Property>
              <Property icon="target" label="Target">
                {view ? (
                  <PropertyLink onClick={() => open({ view, item: target.id })}>
                    <span className="mc-cut">{targetName(target)}</span>
                  </PropertyLink>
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
              {operation.errorCode && (
                <Property icon="warning" label="Error code">
                  <Copied value={operation.errorCode} label="error code" mono bad />
                </Property>
              )}
              <Property icon="add" label="Created">
                {utc(operation.created)}
              </Property>
              <Property icon="play" label="Started">
                {utc(operation.started)}
              </Property>
              <Property icon="check" label="Finished">
                {utc(operation.finished)}
              </Property>
              <Property icon="list" label="Sequence">
                {operation.sequence}
              </Property>
            </Properties>
            <Card title="Steps" {...(steps.length > 0 && !partly && { count: `${done}/${steps.length}` })}>
              <Steps steps={steps} active={active} />
            </Card>
            {input && !partly && <Data title="Input" values={input} wide={!result} />}
            {result && !partly && <Data title="Result" values={result} wide={!input} />}
          </Cards>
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
    "takes longer",
  ]);
  useLabRoute(
    "Mission Control",
    "operation",
    "Operation",
    Object.keys(EXAMPLES),
    Object.keys(EXAMPLES).find((name) => EXAMPLES[name] === item) ?? "",
    (name) => open({ item: EXAMPLES[name]! }),
  );
  const [all, setOperations] = useState(KEPT);
  const fleet = useFleet();
  const { history } = fleet;
  const operations = useMemo(() => operationsIn(state === "takes longer" ? slowed(all) : all, fleet.scene), [all, state, fleet.scene]);
  const summary = useMemo(() => operationSummary(operations, history), [operations, history]);
  const overdue = useMemo(() => overdueIn(operations), [operations]);
  const opening = useRowState(fleet, "operations", "Operations");
  const links = useLinks((operation: Operation) => `kind:${operation.kind}`);
  const [search, setSearch] = useState("");
  const [kind, setKind] = useState("");
  const [slow, setSlow] = useState<number>();
  /** A moment of the rows, by its place in the period. */
  const [chosen, setChosen] = useState<number>();
  const [order, setOrder] = useState(NEWEST);
  /** The list goes on into what was before the period. */
  const [beyond, setBeyond] = useState(false);
  const [turns, setTurns] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [failed, setFailed] = useState(true);
  const timers = useRef<number[]>([]);
  useEffect(() => () => timers.current.forEach(clearTimeout), []);
  // Another period has other moments
  useEffect(() => {
    setChosen(undefined);
    setSlow(undefined);
    setBeyond(false);
  }, [history.period]);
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
        usual={overdue.find((one) => one.operation.id === operation.id)?.usual}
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
  const kept = operations.filter((operation) => turns || !isTurn(operation));
  const known = beyond ? kept : kept.filter(({ created }) => created >= beginOf(history));
  const status = stateNamed(section);
  const ofTarget = known.filter((operation) => !sub || `${operation.target.type}:${operation.target.id}` === sub);
  const many = (name: string) => ofTarget.filter(STATES[name]!).length;
  const time = chosen === undefined ? undefined : momentAt(history, chosen);
  const narrowed = ofTarget.filter(
    (operation) =>
      (!status || STATES[status]!(operation)) &&
      (!kind || operation.kind === kind) &&
      (slow === undefined || tookOf(operation, now()) >= slow) &&
      (!time || (operation.created >= time.from && operation.created < time.to)),
  );
  // The list loads a page at a time, so the slowest have to be found among all
  const shown = order.key === "duration" ? [...narrowed].sort((a, b) => (tookOf(a, now()) - tookOf(b, now())) * (order.descending ? -1 : 1)) : narrowed;
  const go = (next: string, on = sub) => open({ section: next.toLowerCase(), sub: on });
  const is = (choice: Choice) => !target && kind === (choice.kind ?? "") && status === (choice.failed ? "Failed" : "") && slow === choice.slow && (order.key === "duration") === !!choice.slowest;
  /** What a name or a number up there stands for, and nothing else but the moment that was chosen. A second press lets go. */
  const choose = (choice: Choice) => {
    const { kind = "", failed, slow, slowest }: Choice = is(choice) ? {} : choice;
    setKind(kind);
    setSlow(slow);
    setOrder(slowest ? { key: "duration", descending: true } : NEWEST);
    if (sub || (status === "Failed") !== !!failed || (status && !failed)) go(failed ? "Failed" : "", "");
  };
  const reset = () => {
    setKind("");
    setSlow(undefined);
    setChosen(undefined);
    setOrder(NEWEST);
    if (section || sub) go("", "");
  };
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
  /** What the list is narrowed to, in words. */
  const said = [status, kind, target && targetShort(target), slow !== undefined && `over ${seconds(slow)}`, chosen !== undefined && shortMoment(history, chosen)].filter(Boolean).join(" · ");
  return (
    <Page
      label="Operations"
      period={<PeriodFilter />}
      rows={
        <>
          {!loading && overdue.length > 0 && <StillRuns overdue={overdue} open={open} />}
          <Recording
            history={history}
            tracks={operationRows(fleet, summary, is, choose, chosen)}
            open={open}
            waiting={loading}
            notes={opening.notes}
            {...links.rows}
            {...(kind && !links.rows.marked && { marked: [`kind:${kind}`] })}
            chosen={chosen}
            onChoose={setChosen}
            long
          />
        </>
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
            options={Object.keys(STATES).filter((name) => name !== "Cancelled" || name === status || many(name) > 0)}
            counts={Object.fromEntries(Object.keys(STATES).map((name) => [name, many(name)]))}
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
          {slow !== undefined && <OnlyFilter label="Duration" icon="clock" value={`Over ${seconds(slow)}`} clear={() => (setOrder(NEWEST), setSlow(undefined))} />}
          {chosen !== undefined && <OnlyFilter label="Time" icon="scheduled" value={shortMoment(history, chosen)} clear={() => setChosen(undefined)} />}
        </>
      }
      actions={
        <>
          {said && <NarrowedCount shown={narrowed.length} of={known.length} reset={reset} />}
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
      ) : (
        <OperationList
          // What it is narrowed to begins at its first page
          key={[history.period, order.key, said].join("|")}
          operations={shown}
          overdue={overdue}
          search={search}
          open={open}
          cancel={cancel}
          links={links.list}
          order={order}
          onOrder={(next) => setOrder(orderBy(next, order, ["id", "duration", "started"]))}
          said={said && <NarrowedTo shown={narrowed.length} of={known.length} reset={reset} said={said} />}
          end={beyond ? "End of the log." : `End of the last ${PERIODS[history.period].span}.`}
          {...(!beyond && known.length < kept.length && chosen === undefined && { onBeyond: () => setBeyond(true) })}
        />
      )}
    </Page>
  );
}
