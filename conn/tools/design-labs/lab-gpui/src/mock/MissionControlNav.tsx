// Mission Control's section navigation, measured on the running app: a sidebar from 720px of panel
// width, one bar with a section menu below that. Only Tasks and Pull requests open here.
import { Fragment, useId, useRef, useState } from "react";
import { Icon } from "./Icon";
import { BreadcrumbTrail, type Trail } from "./MissionControlBreadcrumb";
import { PULL_REQUESTS } from "./pullRequestFixture";
import { BOARD_TASKS } from "./tasksFixture";
import "./MissionControlNav.css";

interface Section {
  readonly id: string;
  readonly label: string;
  readonly icon: string;
  readonly count?: number;
  /** A dot before the total: something in the section needs a look. */
  readonly problem?: "warning" | "error";
  readonly works?: true;
}
const groups: readonly { readonly heading?: string; readonly sections: readonly Section[] }[] = [
  { sections: [{ id: "dashboard", label: "Dashboard", icon: "apps" }] },
  {
    heading: "Infrastructure",
    sections: [
      { id: "nodes", label: "Nodes", icon: "server", count: 4, problem: "warning" },
      { id: "routes", label: "Routes", icon: "route", count: 21 },
      { id: "firewall", label: "Firewall", icon: "shield" },
      { id: "runners", label: "Runners", icon: "workflow" },
    ],
  },
  {
    heading: "Workloads",
    sections: [
      {
        id: "tasks",
        label: "Tasks",
        icon: "checklist",
        count: BOARD_TASKS.filter((task) => task.lane === "In progress").length,
        works: true,
      },
      {
        id: "pull-requests",
        label: "Pull requests",
        icon: "pull-request",
        // The overview's Open count.
        count: PULL_REQUESTS.filter((pr) => pr.state === "open" || pr.state === "draft").length,
        works: true,
      },
      { id: "projects", label: "Projects", icon: "folder-git", count: 9 },
      { id: "instances", label: "Instances", icon: "package", count: 16 },
      { id: "processes", label: "Processes", icon: "cpu" },
      { id: "schedules", label: "Schedules", icon: "scheduled" },
      { id: "databases", label: "Databases", icon: "database", count: 6 },
    ],
  },
  {
    heading: "History",
    sections: [
      { id: "operations", label: "Operations", icon: "fast" },
      { id: "activity", label: "Activity", icon: "activity" },
    ],
  },
  // Shown while the extension is on.
  { heading: "Extensions", sections: [{ id: "ai-router", label: "AI router", icon: "ai" }] },
];
const sections = groups.flatMap((group) => group.sections);

/** The section a `view` opens: Tasks unless it names another one that works. */
export const openSection = (view: string) => sections.find((entry) => entry.id === view && entry.works)?.id ?? "tasks";

function Row({ section, current, onOpen }: { section: Section; current: string; onOpen: (id: string) => void }) {
  return (
    <button
      type="button"
      aria-current={section.id === current ? "page" : undefined}
      onClick={() => onOpen(section.id)}
    >
      <Icon name={section.icon} />
      <span className="mc-nav-label">{section.label}</span>
      {section.count !== undefined && (
        <span className="mc-nav-count">
          {section.problem && (
            <i data-tone={section.problem} role="img" aria-label="Needs attention" data-tip="Needs attention" />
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
      <div className="mc-nav-group" role="group" aria-label={group.heading}>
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
/** A section without a page in the lab looks like the others and stays where it is. */
const opens = (onOpen: Props["onOpen"]) => (id: string) => {
  if (sections.find((entry) => entry.id === id)?.works) onOpen(id);
};

export function MissionControlSidebar({ current, onOpen }: Props) {
  return (
    <nav className="mc-nav" aria-label="Mission Control">
      <Groups current={current} onOpen={opens(onOpen)} />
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
      <button
        type="button"
        className="mc-bar-button mc-bar-sections"
        aria-label="Sections"
        aria-expanded={open}
        popoverTarget={id}
      >
        <Icon name="list" />
      </button>
      {/* `popover` closes on Escape and on a press outside, and gives the focus back. */}
      <div
        id={id}
        ref={menu}
        popover="auto"
        className="mc-bar-menu"
        onToggle={(event) => setOpen(event.newState === "open")}
      >
        <Groups
          current={current}
          onOpen={(section) => {
            menu.current?.hidePopover();
            opens(onOpen)(section);
          }}
        />
      </div>
      {trail ? (
        <BreadcrumbTrail {...trail} />
      ) : (
        <span className="mc-bar-title">{sections.find((entry) => entry.id === current)?.label}</span>
      )}
      <button type="button" className="mc-bar-button" aria-label="Live updates" data-tip="Live">
        <i className="mc-bar-live" />
      </button>
    </header>
  );
}
