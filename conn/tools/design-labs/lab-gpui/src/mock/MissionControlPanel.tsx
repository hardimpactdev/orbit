// The Mission Control panel (`?panel=mission-control`), Conn's `orbit` add-on: a section navigation
// around the Tasks and Pull requests pages. The other sections are listed but do nothing here.
import { useLayoutEffect, useRef, type ReactNode } from "react";
import { Icon } from "./Icon";
import { useLabRoute } from "./labState";
import { MissionControlPullRequest, PULL_REQUEST_STATES } from "./MissionControlPullRequest";
import { MissionControlTask } from "./MissionControlTask";
import { TASK_STATES } from "./missionControlTasks";
import { PullRequestsPanel } from "./PullRequestsPanel";
import "./MissionControlPanel.css";

/** `view` in the URL is the section; `item` is what is open in it, `section` that item's tab. */
export interface MissionControlRoute {
  readonly view: string;
  readonly item?: string;
  readonly section?: string;
  readonly file?: string;
}

const sections = [
  { id: "dashboard", label: "Dashboard", icon: "home" },
  { id: "tasks", label: "Tasks", icon: "checklist", works: true },
  { id: "pull-requests", label: "Pull requests", icon: "pull-request", works: true },
  { id: "nodes", label: "Nodes", icon: "server" },
  { id: "projects", label: "Projects", icon: "folder" },
  { id: "instances", label: "Instances", icon: "layers" },
  { id: "processes", label: "Processes", icon: "cpu" },
  { id: "schedules", label: "Schedules", icon: "scheduled" },
  { id: "databases", label: "Databases", icon: "database" },
  { id: "firewall", label: "Firewall", icon: "shield-check" },
  { id: "routes", label: "Routes", icon: "route" },
  { id: "operations", label: "Operations", icon: "tool" },
  { id: "activity", label: "Activity", icon: "activity" },
  { id: "runners", label: "Runners", icon: "play" },
  { id: "ai-router", label: "AI router", icon: "ai" },
] as const;

/** The state shown by the open item, or an empty string. */
const stateOf = (states: Record<string, string | number>, item: string) =>
  Object.entries(states).find(([, id]) => String(id) === item)?.[0] ?? "";

export function MissionControlPanel({
  view,
  item,
  section,
  file,
  onRoute,
  board,
}: {
  view: string;
  item: string;
  section: string;
  file: string;
  onRoute: (route: MissionControlRoute) => void;
  /** The Tasks board, which lives in `Panel.tsx`. */
  board: (open: { onTask: (id: number) => void; onPr: (id: string) => void }) => ReactNode;
}) {
  const active = sections.find((entry) => entry.id === view && "works" in entry)?.id ?? "tasks";
  const onTask = (id: number) => onRoute({ view: "tasks", item: String(id) });
  const onPr = (id: string) => onRoute({ view: "pull-requests", item: id });
  useLabRoute(
    "Mission Control",
    "task",
    "Task",
    Object.keys(TASK_STATES),
    active === "tasks" ? stateOf(TASK_STATES, item) : "",
    (state) => onTask(TASK_STATES[state as keyof typeof TASK_STATES]),
  );
  useLabRoute(
    "Mission Control",
    "pullRequest",
    "Pull request",
    Object.keys(PULL_REQUEST_STATES),
    active === "pull-requests" ? stateOf(PULL_REQUEST_STATES, item) : "",
    (state) => onPr(PULL_REQUEST_STATES[state as keyof typeof PULL_REQUEST_STATES]),
  );
  const nav = useRef<HTMLElement>(null);
  // Brings the open section into view in the compact bar
  useLayoutEffect(() => {
    const bar = nav.current;
    const button = bar?.querySelector<HTMLElement>("[aria-current]");
    if (bar && button) bar.scrollLeft = button.offsetLeft - (bar.clientWidth - button.offsetWidth) / 2;
  }, [active]);
  return (
    <div className="mc">
      <div className="mc-layout">
        <nav className="mc-nav" aria-label="Mission Control sections" ref={nav}>
          {sections.map((entry) => (
            <button
              key={entry.id}
              type="button"
              aria-current={entry.id === active ? "page" : undefined}
              aria-disabled={!("works" in entry) || undefined}
              onClick={"works" in entry ? () => onRoute({ view: entry.id }) : undefined}
            >
              <Icon name={entry.icon} />
              {entry.label}
            </button>
          ))}
        </nav>
        <div className="mc-page">
          {active === "tasks" &&
            (item ? (
              <MissionControlTask
                key={item}
                id={Number(item)}
                section={section}
                onSection={(next) => onRoute({ view: active, item, section: next })}
                onBack={() => onRoute({ view: active })}
                onOpenPr={onPr}
              />
            ) : (
              board({ onTask, onPr })
            ))}
          {active === "pull-requests" &&
            (item ? (
              <MissionControlPullRequest
                id={item}
                section={section}
                file={file}
                onSection={(next, path = "") => onRoute({ view: active, item, section: next, file: path })}
                onBack={() => onRoute({ view: active })}
              />
            ) : (
              <PullRequestsPanel
                view={section}
                onView={(next) => onRoute({ view: active, section: next })}
                onOpen={onPr}
              />
            ))}
        </div>
      </div>
    </div>
  );
}
