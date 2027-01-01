// The Mission Control panel (`?panel=mission-control`), Conn's `orbit` add-on: the section navigation
// around the Tasks and Pull requests pages and the ones registered in `mission-control/`.
import { useState, type ReactNode } from "react";
import { useLabChoice, useLabRoute, writeChoice, type LabChoice } from "./labState";
import { hasPage, RegisteredPage } from "./mission-control/registry";
import type { Trail } from "./MissionControlBreadcrumb";
import { ConnectionContext, CONNECTIONS, type Connection } from "./MissionControlConnection";
import { MissionControlBar, MissionControlSidebar, openSection } from "./MissionControlNav";
import { MissionControlPullRequest, PULL_REQUEST_STATES } from "./MissionControlPullRequest";
import { MissionControlPullRequestPage, pullRequestCrumb } from "./MissionControlPullRequestPage";
import { MissionControlTask } from "./MissionControlTask";
import { MissionControlTaskPage, taskCrumb } from "./MissionControlTaskPage";
import { PROPERTY_ICONS, PropertyIconsContext, type PropertyIcons } from "./MissionControlProperties";
import { REVIEW_STATES, TASK_STATES } from "./missionControlTasks";
import { PullRequestsPage } from "./mission-control/pull-requests/PullRequests";
import "./MissionControlPanel.css";

/** `view` in the URL is the section; `item` is what is open in it, `section` that item's tab. */
export interface MissionControlRoute {
  readonly view: string;
  readonly item?: string;
  readonly section?: string;
  readonly sub?: string;
  readonly file?: string;
}

const connection: LabChoice = {
  kind: "choice",
  section: "Mission Control",
  key: "connection",
  label: "Connection",
  options: CONNECTIONS,
  fallback: "live",
};

/** The state shown by the open item, or an empty string. */
const stateOf = (states: Record<string, string | number>, item: string) =>
  Object.entries(states).find(([, id]) => String(id) === item)?.[0] ?? "";

export function MissionControlPanel({
  view,
  item,
  section,
  sub,
  file,
  onRoute,
  board,
}: {
  view: string;
  item: string;
  section: string;
  sub: string;
  file: string;
  onRoute: (route: MissionControlRoute) => void;
  /** The Tasks board, which lives in `Panel.tsx`. */
  board: (open: { onTask: (id: number) => void; onPr: (id: string) => void }) => ReactNode;
}) {
  const active = openSection(view);
  // Where a registered page's detail is, as it says itself.
  const [pageTrail, setPageTrail] = useState<Trail>();
  const onOpen = (id: string) => onRoute({ view: id });
  const onBack = () => onRoute({ view: active });
  const onTask = (id: number) => onRoute({ view: "tasks", item: String(id) });
  const onPr = (id: string, tab = "") => onRoute({ view: "pull-requests", item: id, section: tab });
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
    "review",
    "Task review",
    Object.keys(REVIEW_STATES),
    active === "tasks" ? stateOf(REVIEW_STATES, item) : "",
    (state) => onTask(REVIEW_STATES[state as keyof typeof REVIEW_STATES]),
  );
  useLabRoute(
    "Mission Control",
    "pullRequest",
    "Pull request",
    Object.keys(PULL_REQUEST_STATES),
    active === "pull-requests" ? stateOf(PULL_REQUEST_STATES, item) : "",
    (state) => onPr(PULL_REQUEST_STATES[state as keyof typeof PULL_REQUEST_STATES]),
  );
  // The redesigned detail pages, or the shipped ones they are compared with.
  const redesigned = useLabChoice("Mission Control", "pages", "Detail pages", ["new", "current"]) !== "current";
  const propertyIcons = useLabChoice(
    "Mission Control",
    "propertyIcons",
    "Property icons",
    PROPERTY_ICONS,
    "balanced",
    redesigned,
  ) as PropertyIcons;
  const now = useLabChoice(connection.section, connection.key, connection.label, CONNECTIONS) as Connection;
  return (
    <ConnectionContext value={{ now, retry: () => writeChoice(connection, "live") }}>
    <PropertyIconsContext value={propertyIcons}>
      <div className="mc" data-property-icons={propertyIcons}>
        <div className="mc-layout">
          <MissionControlSidebar current={active} onOpen={onOpen} />
          <div className="mc-content">
            <MissionControlBar
            current={active}
            onOpen={onOpen}
            trail={
              item && redesigned && !hasPage(active)
                ? active === "tasks"
                  ? { list: "Tasks", current: taskCrumb(Number(item)), onBack }
                  : { list: "Pull requests", current: pullRequestCrumb(item), onBack }
                : pageTrail
            }
          />
            <div className="mc-page">
              {hasPage(active) && (
                <RegisteredPage
                  view={active}
                  item={item}
                  section={section}
                  sub={sub}
                  open={(to) => onRoute({ view: active, ...to })}
                  onTrail={setPageTrail}
                />
              )}
              {active === "tasks" &&
                (!item ? (
                  board({ onTask, onPr })
                ) : redesigned ? (
                  <MissionControlTaskPage
                    key={item}
                    id={Number(item)}
                    section={section}
                    onSection={(next) => onRoute({ view: active, item, section: next })}
                    onBack={onBack}
                    onTask={onTask}
                    onPr={onPr}
                  />
                ) : (
                  <MissionControlTask
                    key={item}
                    id={Number(item)}
                    section={section}
                    onSection={(next) => onRoute({ view: active, item, section: next })}
                    onBack={onBack}
                    onOpenPr={onPr}
                  />
                ))}
              {active === "pull-requests" &&
                (!item ? (
                  <PullRequestsPage
                    view={section}
                    onView={(next) => onRoute({ view: active, section: next })}
                    onOpen={onPr}
                  />
                ) : redesigned ? (
                  <MissionControlPullRequestPage
                    id={item}
                    section={section}
                    file={file}
                    onSection={(next, path = "") => onRoute({ view: active, item, section: next, file: path })}
                    onBack={onBack}
                    onTask={onTask}
                  />
                ) : (
                  <MissionControlPullRequest
                    id={item}
                    section={section}
                    file={file}
                    onSection={(next, path = "") => onRoute({ view: active, item, section: next, file: path })}
                    onBack={onBack}
                  />
                ))}
            </div>
          </div>
        </div>
      </div>
    </PropertyIconsContext>
    </ConnectionContext>
  );
}
