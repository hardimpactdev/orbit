// The Routes page: what the fleet's domains were asked for and could not answer, then every domain, what it leads to
// and whether it works.
import { useMemo, useState } from "react";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { Recording } from "../recording/Recording";
import { routeRows } from "../recording/routes";
import { plural } from "../recording/words";
import {
  EmptyState,
  Failed,
  Filter,
  instanceById,
  instanceName,
  Loading,
  Menu,
  Missing,
  NODES,
  nodeById,
  Page,
  PanelBarButton,
  projectById,
  PropertyLink,
  Status,
  Table,
  useLabChoice,
  usePrompt,
  type PageProps,
} from "../shared";
import { KINDS, PUBLICATIONS, RENEWED, ROUTES, routesIn, type Route } from "./fixture";
import { RouteDetail } from "./RouteDetail";
import { RouteStatus } from "./RouteStatus";
import "./routes.css";

/** How many routes have each value of a field. */
const countBy = (routes: readonly Route[], value: (route: Route) => string) =>
  routes.reduce<Record<string, number>>((sum, route) => ({ ...sum, [value(route)]: (sum[value(route)] ?? 0) + 1 }), {});
/** The nodes that serve routes and are there to be asked. */
const SERVING = NODES.filter((node) => node.online && node.roles.some((role) => role === "app-dev" || role === "app-prod"));

/** What a route leads to, in one name. */
function targetOf(route: Route) {
  const instance = route.targets[0] && instanceById(route.targets[0].instanceId);
  return instance ? instanceName(instance) : (route.process?.name ?? route.upstream ?? route.provenance);
}

/** How long the certificate lasts if nothing renews it. Only one that was not renewed in time asks for a look. */
function Certificate({ certificate, status }: Route) {
  if (!certificate) return status === "failed" ? "None" : "—";
  const { days, by } = certificate;
  return (
    <span data-tip={`${by.startsWith("node") ? `From ${by}, whose own certificate` : `From ${by}. It`} lasts ${plural(days, "day")}${days < RENEWED ? ", and was not renewed" : ""}`}>
      {days < RENEWED ? <Status state="attention">{plural(days, "day")}</Status> : plural(days, "day")}
    </span>
  );
}

const matches = (route: Route, words: string) =>
  [
    route.domain,
    route.kind,
    route.publication,
    route.provenance,
    route.status,
    route.upstream,
    targetOf(route),
    route.projectId && projectById(route.projectId)?.name,
    nodeById(route.nodeId)?.name,
  ].some((value) => value?.toLowerCase().includes(words));

export default function RoutesPage({ item, open }: PageProps) {
  const state = useLabChoice("Mission Control", "routesState", "Routes", ["ready", "loading", "error", "empty"]);
  const [search, setSearch] = useState("");
  const [kind, setKind] = useState("");
  const [publication, setPublication] = useState("");
  const [failedOnce, setRetried] = useState(false);
  const [converging, setConverging] = useState("");
  const said = usePrompt();
  const fleet = useFleet();
  const routes = useMemo(() => routesIn(fleet.scene), [fleet.scene]);
  const tracks = useMemo(() => routeRows(fleet, routes), [fleet.history, routes]);
  const opening = useRowState(fleet, "requests", "Requests");
  const links = useLinks((route: Route) => `route:${route.id}`);

  if (item) {
    const route = ROUTES.find((entry) => entry.id === item);
    return route && state !== "loading" ? (
      <RouteDetail key={route.id} route={route} open={open} />
    ) : (
      <Missing list="Routes" current={route?.domain ?? item} onBack={() => open({})}>
        {route ? "Loading…" : "There is no such route. It may have been removed."}
      </Missing>
    );
  }

  const words = search.trim().toLowerCase();
  const filtered = !!(words || kind || publication);
  const shown = routes.filter(
    (route) =>
      (!kind || route.kind === kind) &&
      (!publication || route.publication === publication) &&
      (!words || matches(route, words)),
  );
  const converge = (node: string) => {
    setConverging(node);
    setTimeout(() => {
      setConverging("");
      said.tell(`Started route converge on ${node}.`);
    }, 1200);
  };
  const reset = () => {
    setSearch("");
    setKind("");
    setPublication("");
  };
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Routes" title={<span aria-hidden="true">Routes</span>}>
        {state === "empty" ? (
          <EmptyState icon="route" title="No routes">
            A route appears here once an instance or a process has a domain.
          </EmptyState>
        ) : (
          <Failed title="Routes not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  return (
    <Page
      label="Routes"
      period={<PeriodFilter />}
      rows={<Recording history={fleet.history} tracks={tracks} open={open} waiting={loading} notes={opening.notes} {...links.rows} long />}
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter
            label="Publication"
            icon="globe"
            value={publication}
            options={PUBLICATIONS}
            counts={countBy(routes, (route) => route.publication)}
            onChange={setPublication}
          />
          <Filter label="Kind" value={kind} options={KINDS} counts={countBy(routes, (route) => route.kind)} onChange={setKind} />
        </>
      }
      actions={
        <Menu
          label="Converge node"
          entries={[
            { heading: "Converge routes on" },
            ...SERVING.map((node) => ({ label: node.name, icon: "server", run: () => converge(node.name) })),
          ]}
        >
          {(opener) => (
            <PanelBarButton
              icon={converging ? "spinner" : "retry"}
              label={converging ? `Converging ${converging}…` : "Converge node"}
              aria-busy={!!converging || undefined}
              disabled={!!converging}
              {...opener}
            />
          )}
        </Menu>
      }
    >
      {said.view && <div className="mcx-routes-said">{said.view}</div>}
      {loading ? (
        <Loading />
      ) : state === "error" && !failedOnce ? (
        <Failed title="Routes not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
      ) : (
        <>
          <Table
            label="Routes"
            {...links.list}
            rows={shown}
            rowId={(route) => route.id}
            onOpen={(route) => open({ item: route.id })}
            detail={(route, out) =>
              [
                out.includes("target") && targetOf(route),
                route.kind,
                route.publication,
                out.includes("certificate") && route.certificate && route.certificate.days < RENEWED && `Certificate lasts ${plural(route.certificate.days, "day")}`,
              ]
                .filter(Boolean)
                .join(" · ")
            }
            empty="No matching routes."
            columns={[
              { key: "domain", label: "Domain", flex: true, cell: (route) => route.domain, sort: (route) => route.domain },
              { key: "target", label: "Target", flex: true, cell: targetOf, sort: targetOf, from: 640 },
              { key: "kind", label: "Kind", cell: (route) => route.kind, sort: (route) => route.kind, from: 760, width: "104px" },
              {
                key: "publication",
                label: "Publication",
                cell: (route) => route.publication,
                sort: (route) => route.publication,
                from: 760,
                width: "128px",
              },
              {
                key: "certificate",
                label: "Certificate",
                cell: (route) => <Certificate {...route} />,
                sort: ({ certificate }) => certificate?.days ?? -1,
                from: 640,
                width: "128px",
              },
              { key: "status", label: "Status", width: "104px", cell: (route) => <RouteStatus route={route} />, sort: (route) => route.status },
            ]}
          />
          {filtered && (
            <p className="mcx-routes-found">
              {shown.length} of {routes.length}
              <PropertyLink action onClick={reset}>
                Reset
              </PropertyLink>
            </p>
          )}
        </>
      )}
    </Page>
  );
}
