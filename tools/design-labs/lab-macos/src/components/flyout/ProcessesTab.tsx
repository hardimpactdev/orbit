import { MOCK_PROCESSES, type ManagedProcess } from "../../data";
import { ProcessIcon } from "./icons";
import { EmptyLine, IconButton, Row, Rows, Working } from "./kit";
import type { OrbitState, ProcessState } from "./state";

// Processes: one list in alphabetical order, whatever manages them. Each has its icon in front
// and start, stop or restart at the end.

const DETAIL: Record<ProcessState, string> = {
  running: "Running",
  stopped: "Stopped",
  starting: "Starting…",
  stopping: "Stopping…",
  restarting: "Restarting…",
};

const SORTED = [...MOCK_PROCESSES].sort((a, b) => a.name.localeCompare(b.name));

export function ProcessesTab({ state, query = "" }: { state: OrbitState; query?: string }) {
  const q = query.trim().toLowerCase();
  const shown = SORTED.filter((p) => !q || p.name.toLowerCase().includes(q));
  if (shown.length === 0) return <EmptyLine>No processes match “{query.trim()}”.</EmptyLine>;
  return (
    <Rows>
      {shown.map((process) => (
        <ProcessRow key={process.name} process={process} state={state} />
      ))}
    </Rows>
  );
}

function ProcessRow({ process, state }: { process: ManagedProcess; state: OrbitState }) {
  const current = state.processes[process.name];
  const busy = current === "starting" || current === "stopping" || current === "restarting";
  // System daemons, and the agent behind this panel, only restart.
  const restartOnly = process.scope === "system";
  const control = (action: "start" | "stop" | "restart") => () => state.controlProcess(process.name, action);
  return (
    <Row
      leading={<ProcessIcon name={process.name} />}
      title={process.name}
      detail={current === "running" && process.pid ? `Running · pid ${process.pid}` : DETAIL[current]}
      trailing={
        busy ? (
          <span className="grid size-[28px] place-items-center">
            <Working />
          </span>
        ) : current === "stopped" ? (
          <IconButton icon="play" help={`Start ${process.name}`} onClick={control("start")} disabled={!state.online} />
        ) : (
          <>
            <IconButton icon="arrow-path" help={`Restart ${process.name}`} onClick={control("restart")} disabled={!state.online} />
            {!restartOnly && (
              <IconButton icon="stop" help={`Stop ${process.name}`} onClick={control("stop")} disabled={!state.online} />
            )}
          </>
        )
      }
    />
  );
}
