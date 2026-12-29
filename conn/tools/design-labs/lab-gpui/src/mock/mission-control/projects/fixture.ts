// The Projects page's invented records. Names shared with other pages come from `../shared/fleet`; what a project's
// instances and schedules are doing comes from their own pages.
import { RECORDS } from "../instances/fixture";
import { SCHEDULES } from "../schedules/fixture";
import { PROJECTS, type FleetProject } from "../shared";

export interface ProjectRecord extends FleetProject {
  readonly url: string;
  readonly branch: string;
  readonly root?: string;
  /** Three capitals before a task's number: `ORB-303`. */
  readonly code?: string;
}

/** What differs from `main`, `/srv/projects/<slug>` and the name's first three letters. */
const special: Readonly<Record<string, Partial<ProjectRecord>>> = {
  orbit: { root: "/srv/workspace" },
  harbor: { branch: "trunk" },
};
/** No code was chosen yet. */
const WITHOUT_CODE = "compass";

export const PROJECT_RECORDS: readonly ProjectRecord[] = PROJECTS.map((project) => ({
  ...project,
  url: `https://git.example.com/${project.repository}`,
  branch: "main",
  root: `/srv/projects/${project.slug}`,
  ...(project.id !== WITHOUT_CODE && { code: project.name.slice(0, 3).toUpperCase() }),
  ...special[project.id],
}));

/** By name, as every list in the panel. */
export const instancesOf = (project: string) =>
  RECORDS.filter((record) => record.projectId === project).sort((a, b) => a.name.localeCompare(b.name));

/** The schedules of a project's instances, as the Schedules page has them. */
export const schedulesOf = (project: string) => {
  const names = new Map(instancesOf(project).map((record) => [record.id, `${record.projectId}/${record.name}`]));
  return SCHEDULES.flatMap((schedule) => {
    const instance = schedule.owner.type === "instance" && names.get(schedule.owner.id);
    return instance ? [{ ...schedule, instance }] : [];
  });
};
export type ProjectSchedule = ReturnType<typeof schedulesOf>[number];
