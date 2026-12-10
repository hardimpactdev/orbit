import type { ReactNode } from "react";
import { MOCK_TOOLS, type ManagedTool } from "../../data";
import { HeroIcon } from "../HeroIcon";
import { ToolIcon } from "./icons";
import { EmptyLine, Hairline, IconButton, KitButton, Row, Rows, SectionLabel, Working } from "./kit";
import { UPDATABLE, type OrbitState, type UpdateState } from "./state";

// Tools: updates first, then everything else installed. Search and Update All live in the header.

const KIND: Record<ManagedTool["kind"], string> = { formula: "Formula", cask: "App", system: "Orbit" };

function matches(tool: ManagedTool, query: string) {
  const q = query.trim().toLowerCase();
  return !q || tool.title.toLowerCase().includes(q) || tool.name.toLowerCase().includes(q);
}

export function ToolsTab({
  state,
  query = "",
  onUpdate,
  onQuit,
}: {
  state: OrbitState;
  query?: string;
  /** Update these tools; asks first when an open app has to quit. */
  onUpdate: (names: string[]) => void;
  /** Quit this app to finish an update that waits on it. */
  onQuit: (name: string) => void;
}) {
  const waiting = state.progress.waiting;
  const updateRows = UPDATABLE.filter((t) => matches(t, query));
  const installed = MOCK_TOOLS.filter((t) => !t.outdated && matches(t, query));

  return (
    <>
      {/* KitNotice: an update that automatic maintenance started waits on an open app. */}
      {waiting && (
        <>
          <Row
            leading={<HeroIcon name="exclamation-triangle" size={15} className="text-kit-warning" />}
            title={`Quit ${waiting.title} to finish its update.`}
            trailing={<KitButton onClick={() => onQuit(waiting.name)}>Quit</KitButton>}
          />
          <Hairline />
        </>
      )}
      {updateRows.length > 0 && (
        <>
          <SectionLabel title="Updates" first={!waiting} />
          <Rows>
            {updateRows.map((tool) => (
              <UpdateRow key={tool.name} tool={tool} state={state} onUpdate={onUpdate} onQuit={onQuit} />
            ))}
          </Rows>
        </>
      )}
      {installed.length > 0 && (
        <>
          <SectionLabel title="Installed" first={updateRows.length === 0} />
          <Rows>
            {installed.map((tool) => (
              <Row
                key={tool.name}
                leading={<ToolIcon name={tool.name} />}
                title={tool.title}
                detail={`${KIND[tool.kind]} · ${tool.current}`}
              />
            ))}
          </Rows>
        </>
      )}
      {updateRows.length === 0 && installed.length === 0 && (
        <EmptyLine>No tools match “{query.trim()}”.</EmptyLine>
      )}
    </>
  );
}

function UpdateRow({
  tool,
  state,
  onUpdate,
  onQuit,
}: {
  tool: ManagedTool;
  state: OrbitState;
  onUpdate: (names: string[]) => void;
  onQuit: (name: string) => void;
}) {
  const current: UpdateState = state.updates[tool.name];
  const detail: Record<UpdateState, ReactNode> = {
    available: `${tool.current} → ${tool.latest}`,
    queued: "Waiting…",
    updating: `Updating to ${tool.latest}…`,
    waiting: `Quit ${tool.title} to finish`,
    done: `Updated to ${tool.latest}`,
  };
  const trailing: Record<UpdateState, ReactNode> = {
    available: (
      <IconButton
        icon="arrow-down-circle"
        help={`Update ${tool.title}`}
        disabled={!state.online}
        onClick={() => onUpdate([tool.name])}
      />
    ),
    queued: <HeroIcon name="clock" size={14} className="text-kit-tertiary" />,
    updating: <Working />,
    waiting: (
      <IconButton
        icon="exclamation-circle"
        help={`Quit ${tool.title} and finish the update`}
        className="text-kit-warning hover:text-kit-warning"
        onClick={() => onQuit(tool.name)}
      />
    ),
    done: <HeroIcon name="check-circle" size={14} />,
  };
  return (
    <Row
      leading={<ToolIcon name={tool.name} />}
      title={tool.title}
      detail={detail[current]}
      trailing={trailing[current]}
    />
  );
}
