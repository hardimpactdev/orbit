// The Routes page: every domain the fleet answers at, what it leads to, and whether it works.
import { useState } from "react";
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
  Table,
  useLabChoice,
  usePrompt,
  type PageProps,
} from "../shared";
import { KINDS, PUBLICATIONS, ROUTES, type Route } from "./fixture";
import { RouteDetail } from "./RouteDetail";
import { RouteStatus } from "./RouteStatus";
import "./routes.css";

/** How many routes have each value of a field. */
const countBy = (value: (route: Route) => string) =>
  ROUTES.reduce<Record<string, number>>((sum, route) => ({ ...sum, [value(route)]: (sum[value(route)] ?? 0) + 1 }), {});
/** The nodes that serve routes and are there to be asked. */
const SERVING = NODES.filter((node) => node.online && node.roles.some((role) => role === "app-dev" || role === "app-prod"));

/** What a route leads to, in one name. */
function targetOf(route: Route) {
  const instance = route.targets[0] && instanceById(route.targets[0].instanceId);
  return instance ? instanceName(instance) : (route.process?.name ?? route.upstream ?? route.provenance);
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
  const shown = ROUTES.filter(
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
  return (
    <Page
      label="Routes"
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
            counts={countBy((route) => route.publication)}
            onChange={setPublication}
          />
          <Filter label="Kind" value={kind} options={KINDS} counts={countBy((route) => route.kind)} onChange={setKind} />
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
      {state === "loading" ? (
        <Loading />
      ) : state === "error" && !failedOnce ? (
        <Failed title="Routes not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
      ) : state === "empty" ? (
        <EmptyState icon="route" title="No routes">
          A route appears here once an instance or a process has a domain.
        </EmptyState>
      ) : (
        <>
          <Table
            label="Routes"
            roomy
            rows={shown}
            rowId={(route) => route.id}
            onOpen={(route) => open({ item: route.id })}
            detail={(route) => [targetOf(route), route.kind, route.publication].join(" · ")}
            empty="No matching routes."
            columns={[
              { key: "domain", label: "Domain", flex: true, cell: (route) => route.domain, sort: (route) => route.domain },
              { key: "target", label: "Target", flex: true, cell: targetOf, sort: targetOf, muted: true, from: 640 },
              { key: "kind", label: "Kind", cell: (route) => route.kind, sort: (route) => route.kind, muted: true, from: 640 },
              {
                key: "publication",
                label: "Publication",
                cell: (route) => route.publication,
                sort: (route) => route.publication,
                muted: true,
                from: 640,
              },
              { key: "status", label: "Status", cell: (route) => <RouteStatus route={route} />, sort: (route) => route.status },
            ]}
          />
          {filtered && (
            <p className="mcx-routes-found">
              {shown.length} of {ROUTES.length}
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
