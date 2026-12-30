// The Projects page: the list, and a project with its overview, its dependencies and its documents.
import { useState } from "react";
import { formatAge } from "../../pullRequestFixture";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { KnownCell, knownOf, knownOrder } from "../recording/Known";
import { projectRows } from "../recording/projects";
import { Recording } from "../recording/Recording";
import { EmptyState, Failed, Loading, Missing, Page, Status, Table, type PageProps } from "../shared";
import { instancesOf, PROJECT_RECORDS, projectsIn, type ProjectRecord } from "./fixture";
import { Project } from "./Project";
import { useFixture } from "./useFixture";
import "./projects.css";

/** The last deployment of what a project has in production: when it went live, or why it did not. */
function Last({ deployment }: { deployment: ReturnType<typeof lastOf> }) {
  if (!deployment) return <span className="mcx-recording-none">—</span>;
  const ago = formatAge(deployment.minutesAgo);
  if (deployment.status === "Failed") return <Status state="failed">Failed {ago}</Status>;
  return deployment.status === "Running" ? <Status state="running">Running</Status> : <span className="mc-quiet">{ago}</span>;
}
const lastOf = (instances: ReturnType<typeof instancesOf>) => instances.find(({ kind }) => kind === "production")?.deployments[0];

export default function ProjectsPage(props: PageProps) {
  const { item, open } = props;
  const [state, setState] = useFixture("projectsState", "Projects", ["ready", "loading", "error", "empty"]);
  const [search, setSearch] = useState("");
  const [codes, setCodes] = useState<Readonly<Record<string, string>>>({});
  const fleet = useFleet();
  const { history, scene } = fleet;
  const links = useLinks((project: ProjectRecord) => `project:${project.id}`);
  const rows = useRowState(fleet, "deployments", "Deployments");
  const projects = projectsIn(PROJECT_RECORDS, scene).map((project) => (codes[project.id] ? { ...project, code: codes[project.id]! } : project));

  if (item) {
    const project = projects.find((entry) => entry.id === item);
    return project ? (
      <Project
        key={item}
        {...props}
        project={project}
        onCode={(code) => setCodes({ ...codes, [project.id]: code })}
      />
    ) : (
      <Missing list="Projects" current={item} onBack={() => open({})}>
        There is no project “{item}”.
      </Missing>
    );
  }

  const words = search.trim().toLowerCase();
  const shown = projects.filter((project) =>
    [project.name, project.slug, project.code, project.branch, project.repository, project.url].some((text) =>
      text?.toLowerCase().includes(words),
    ),
  );
  const known = (project: ProjectRecord) => knownOf(history.safety, history.open.total !== undefined, project.id);
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Projects" title={<span aria-hidden="true">Projects</span>}>
        {state === "empty" ? (
          <EmptyState icon="folder-git" title="No projects">
            A project appears here once Orbit has its repository.
          </EmptyState>
        ) : (
          <Failed title="Projects not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = rows.waiting || state === "loading";
  return (
    <Page
      label="Projects"
      period={<PeriodFilter />}
      rows={
        <Recording
          history={history}
          tracks={projectRows(fleet)}
          open={open}
          waiting={loading}
          notes={{ ...rows.notes, ...(fleet.state === "new" && { vulnerabilities: "Nothing is known yet. The first lookup runs tomorrow at 06:00." }) }}
          {...links.rows}
        />
      }
      line={false}
      search={search}
      onSearch={setSearch}
    >
      {loading ? (
        <Loading />
      ) : state === "error" ? (
        <Failed title="Projects not loaded" message="The Hub did not answer in time." retry={() => setState("ready")} />
      ) : (
        <Table
          label="Projects"
          roomy
          {...links.list}
          rows={shown}
          rowId={(project) => project.id}
          onOpen={(project) => open({ item: project.id })}
          sortedBy={{ key: "name" }}
          empty="No project matches."
          detail={(p) => {
            const at = known(p);
            return at?.known ? `${at.urgent ? `${at.urgent} of ` : ""}${at.known} ${at.known === 1 ? "vulnerability" : "vulnerabilities"}${at.urgent ? " for you" : ""}` : null;
          }}
          columns={[
            { key: "name", label: "Name", cell: (p) => p.name, sort: (p) => p.name, flex: true },
            { key: "slug", label: "Slug", cell: (p) => p.slug, sort: (p) => p.slug, flex: true, from: 900, muted: true },
            { key: "branch", label: "Default branch", cell: (p) => p.branch, sort: (p) => p.branch, from: 700, width: "144px", muted: true },
            {
              key: "last",
              label: "Last deployment",
              cell: (p) => <Last deployment={lastOf(instancesOf(p.id, scene))} />,
              sort: (p) => -(lastOf(instancesOf(p.id, scene))?.minutesAgo ?? Infinity),
              width: "156px",
            },
            { key: "vulnerabilities", label: "Vulnerabilities", cell: (p) => <KnownCell known={known(p)} />, sort: (p) => knownOrder(known(p)), from: 620, width: "184px" },
            {
              key: "instances",
              label: "Instances",
              cell: (p) => instancesOf(p.id, scene).length,
              sort: (p) => instancesOf(p.id, scene).length,
              align: "end",
              width: "108px",
              muted: true,
            },
          ]}
        />
      )}
    </Page>
  );
}
