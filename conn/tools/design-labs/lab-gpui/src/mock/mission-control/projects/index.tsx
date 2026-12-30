// The Projects page: the list, and a project with its overview, its dependencies and its documents.
import { useState } from "react";
import { EmptyState, Failed, Loading, Missing, Page, Table, type PageProps } from "../shared";
import { instancesOf, PROJECT_RECORDS } from "./fixture";
import { Project } from "./Project";
import { useFixture } from "./useFixture";
import "./projects.css";

export default function ProjectsPage(props: PageProps) {
  const { item, open } = props;
  const [state, setState] = useFixture("projectsState", "Projects", ["ready", "loading", "error", "empty"]);
  const [search, setSearch] = useState("");
  const [codes, setCodes] = useState<Readonly<Record<string, string>>>({});
  const projects = PROJECT_RECORDS.map((project) => (codes[project.id] ? { ...project, code: codes[project.id]! } : project));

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
  return (
    <Page label="Projects" search={search} onSearch={setSearch}>
      {state === "loading" ? (
        <Loading />
      ) : state === "error" ? (
        <Failed title="Projects not loaded" message="The Hub did not answer in time." retry={() => setState("ready")} />
      ) : state === "empty" ? (
        <EmptyState icon="folder-git" title="No projects">
          A project appears here once Orbit has its repository.
        </EmptyState>
      ) : (
        <Table
          label="Projects"
          rows={shown}
          rowId={(project) => project.id}
          onOpen={(project) => open({ item: project.id })}
          sortedBy={{ key: "name" }}
          empty="No project matches."
          columns={[
            { key: "name", label: "Name", cell: (p) => p.name, sort: (p) => p.name, width: "34%" },
            { key: "slug", label: "Slug", cell: (p) => p.slug, sort: (p) => p.slug, width: "24%", muted: true },
            { key: "branch", label: "Default branch", cell: (p) => p.branch, sort: (p) => p.branch, from: 520, muted: true },
            {
              key: "instances",
              label: "Instances",
              cell: (p) => instancesOf(p.id).length,
              sort: (p) => instancesOf(p.id).length,
              align: "end",
              muted: true,
            },
          ]}
        />
      )}
    </Page>
  );
}
