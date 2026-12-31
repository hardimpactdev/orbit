// Mission Control's section navigation, measured on the running app: a sidebar from 720px of panel
// width, one bar with a section menu below that.
import { Fragment, useId, useRef, useState, useSyncExternalStore } from "react";
import { IconButton } from "./Button";
import { Icon } from "./Icon";
import "./Menu.css";
import { BreadcrumbTrail, type Trail } from "./MissionControlBreadcrumb";
import { INSTANCES } from "./mission-control/shared/fleet";
import { ConnectionStatus } from "./MissionControlConnection";
import { PULL_REQUESTS } from "./pullRequestFixture";
import { readChoice, subscribe } from "./labState";
import { BOARD_TASKS } from "./tasksFixture";
import "./MissionControlNav.css";

const TASKS_IN_PROGRESS = BOARD_TASKS.filter((task) => task.lane === "In progress").length;

interface Section {
  readonly id: string;
  readonly label: string;
  readonly icon: string;
  readonly count?: number;
  /** A dot, before the total where there is one: the worst state on the section's page, by `health.ts`. */
  readonly problem?: "warning" | "error";
}
const groups: readonly { readonly heading?: string; readonly sections: readonly Section[] }[] = [
  { sections: [{ id: "dashboard", label: "Dashboard", icon: "apps", problem: "error" }] },
  {
    heading: "Infrastructure",
    sections: [
      { id: "nodes", label: "Nodes", icon: "server", count: 4, problem: "error" },
      { id: "routes", label: "Routes", icon: "route", count: 24, problem: "error" },
      { id: "firewall", label: "Firewall", icon: "shield", problem: "error" },
      { id: "runners", label: "Runners", icon: "workflow", problem: "error" },
    ],
  },
  {
    heading: "Workloads",
    sections: [
      {
        id: "tasks",
        label: "Tasks",
        icon: "checklist",
        count: TASKS_IN_PROGRESS,
      },
      {
        id: "pull-requests",
        label: "Pull requests",
        icon: "pull-request",
        // The overview's Open count.
        count: PULL_REQUESTS.filter((pr) => pr.state === "open" || pr.state === "draft").length,
      },
      { id: "projects", label: "Projects", icon: "folder-git", count: 9, problem: "error" },
      { id: "instances", label: "Instances", icon: "package", count: INSTANCES.length, problem: "error" },
      { id: "processes", label: "Processes", icon: "cpu", count: 30, problem: "error" },
      { id: "schedules", label: "Schedules", icon: "scheduled", count: 15, problem: "error" },
      { id: "databases", label: "Databases", icon: "database", count: 12, problem: "error" },
    ],
  },
  {
    heading: "History",
    sections: [
      { id: "operations", label: "Operations", icon: "fast", count: 4, problem: "error" },
      { id: "activity", label: "Activity", icon: "activity" },
    ],
  },
  // Shown while the extension is on.
  { heading: "Extensions", sections: [{ id: "ai-router", label: "AI router", icon: "ai", problem: "error" }] },
];
const sections = groups.flatMap((group) => group.sections);

/** The section a `view` opens: Tasks unless it names another one. */
export const openSection = (view: string) => sections.find((entry) => entry.id === view)?.id ?? "tasks";

/** The Dashboard's states in which it says "All is well." While it does, no section has a dot. */
const WELL = ["all clear", "all safe", "new"];

function Row({ section, current, onOpen }: { section: Section; current: string; onOpen: (id: string) => void }) {
  const well = useSyncExternalStore(subscribe, () => WELL.includes(readChoice("Mission Control", "dashboardState", ""))) && current === "dashboard";
  const problem = well ? undefined : section.problem;
  return (
    <button
      type="button"
      aria-current={section.id === current ? "page" : undefined}
      onClick={() => onOpen(section.id)}
    >
      <Icon name={section.icon} />
      <span className="mc-nav-label">{section.label}</span>
      {(section.count !== undefined || problem) && (
        <span className="mc-nav-count">
          {problem && (
            <i data-tone={problem} role="img" aria-label="Needs attention" data-tip="Needs attention" />
          )}
          {section.count}
        </span>
      )}
    </button>
  );
}

/** The groups of the sidebar and of the menu. */
function Groups({ current, onOpen }: { current: string; onOpen: (id: string) => void }) {
  return groups.map((group) => (
    <Fragment key={group.heading ?? ""}>
      {group.heading && <h3>{group.heading}</h3>}
      <div className="mc-nav-group side-list" role="group" aria-label={group.heading}>
        {group.sections.map((section) => (
          <Row key={section.id} section={section} current={current} onOpen={onOpen} />
        ))}
      </div>
    </Fragment>
  ));
}

interface Props {
  readonly current: string;
  readonly onOpen: (id: string) => void;
}
export function MissionControlSidebar({ current, onOpen }: Props) {
  return (
    <nav className="mc-nav" aria-label="Mission Control">
      <Groups current={current} onOpen={onOpen} />
    </nav>
  );
}

/** On a detail page the bar holds its breadcrumbs, so a narrow panel has one bar, not two. */
export function MissionControlBar({ current, onOpen, trail }: Props & { trail?: Trail | undefined }) {
  const id = useId();
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  return (
    <header className="mc-bar">
      <span className="mc-bar-sections">
        <IconButton icon="list" label="Sections" aria-expanded={open} popoverTarget={id} />
      </span>
      {/* `popover` closes on Escape and on a press outside, and gives the focus back. */}
      <div
        id={id}
        ref={menu}
        popover="auto"
        className="lab-menu mc-bar-menu"
        onToggle={(event) => setOpen(event.newState === "open")}
      >
        <Groups
          current={current}
          onOpen={(section) => {
            menu.current?.hidePopover();
            onOpen(section);
          }}
        />
      </div>
      {trail ? (
        <BreadcrumbTrail {...trail} />
      ) : (
        <span className="mc-bar-title">{sections.find((entry) => entry.id === current)?.label}</span>
      )}
      <ConnectionStatus />
    </header>
  );
}
