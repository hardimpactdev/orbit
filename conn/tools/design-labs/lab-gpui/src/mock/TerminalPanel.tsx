// The Terminal panel (`?panel=terminal`), from GPUI `conn-panel-terminal/src/lib.rs`. What floats over the
// first row there, the machine's name, Clear and Restart, stands in the shared bar. Conn names only a remote
// machine; the local one goes by "This Mac", as in Conn's Devices. The output is invented
// (`terminalFixture.ts`) and nothing can be typed.
import { Fragment, useEffect, useLayoutEffect, useRef, useState } from "react";
import { observeResize } from "../../../lab-shared/observeResize";
import { useLabChoice, writeChoice, type LabChoice } from "./labState";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarText } from "./PanelBar";
import { FOLDER, MACHINE, output, prompt, type Line } from "./terminalFixture";
import "./TerminalPanel.css";

const REMOTE = ["running", "connecting", "reconnecting", "input lost", "exited", "failed", "not running"] as const;
const LOCAL = ["running", "checking folder", "exited", "failed"] as const;

/** The line under the terminal; none while the shell simply runs. */
function note(session: string, remote: boolean) {
  switch (session) {
    case "connecting":
      return `Connecting to ${MACHINE}…`;
    case "checking folder":
      return "Checking this thread's folder…";
    case "reconnecting":
      return `Reconnecting to ${MACHINE}… Typing is paused until the terminal is back.`;
    case "input lost":
      return "Reconnected. The last keys you typed may not have reached the shell.";
    case "exited":
      return "Shell process exited.";
    case "not running":
      return "Terminal unavailable: it is not running. Restart opens a new one.";
    case "failed":
      return remote
        ? "Terminal unavailable: the terminal failed to start"
        : `Shell failed to start: This thread's folder ${FOLDER} no longer exists. Restore the folder at this path, then restart the terminal; Conn will not recreate it or start the terminal anywhere else.`;
    default:
      return undefined;
  }
}

const Pieces = ({ line }: { line: Line }) =>
  line.map((piece, index) =>
    typeof piece === "string" ? (
      <Fragment key={index}>{piece}</Fragment>
    ) : (
      // Bold brightens the first eight colours.
      <span key={index} data-ansi={piece[2] && piece[1] < 8 ? piece[1] + 8 : piece[1]} data-bold={piece[2]}>
        {piece[0]}
      </span>
    ),
  );

export function TerminalPanel() {
  const remote = useLabChoice("Terminal", "machine", "Machine", [MACHINE, "this Mac"], MACHINE) === MACHINE;
  const options: readonly string[] = remote ? REMOTE : LOCAL;
  const choice: LabChoice = {
    kind: "choice",
    section: "Terminal",
    key: "session",
    label: "Session",
    options,
    fallback: "running",
  };
  const chosen = useLabChoice(choice.section, choice.key, choice.label, options, choice.fallback);
  const session = options.includes(chosen) ? chosen : "running";
  // What the screen holds: the sample's commands, nothing, or only a new prompt.
  const [screen, setScreen] = useState<"output" | "starting" | "prompt">("output");
  const view = useRef<HTMLDivElement>(null);
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);
  const blank = screen === "starting" || ["connecting", "checking folder", "failed", "not running"].includes(session);
  const ended = session === "exited";
  const shell = remote ? MACHINE : "mac";
  // A terminal shows its last row, also after its size or its font changed
  useLayoutEffect(() => {
    const element = view.current!;
    const toEnd = () => {
      element.scrollTop = element.scrollHeight;
    };
    toEnd();
    void document.fonts.ready.then(toEnd);
    return observeResize(element, toEnd);
  }, [session, screen, remote]);
  const text = note(session, remote);
  const machine = remote ? MACHINE : "This Mac";
  return (
    <div className="lab-terminal">
      <PanelBar label="Terminal toolbar">
        <PanelBarGroup wide role="group" aria-label={`Terminal on ${machine}`}>
          <PanelBarText>{machine}</PanelBarText>
        </PanelBarGroup>
        <PanelBarGroup>
          <PanelBarButton icon="clean" label="Clear terminal" onClick={() => setScreen("prompt")} />
          <PanelBarButton
            icon="refresh"
            label="Restart terminal"
            onClick={() => {
              writeChoice(choice, "running");
              setScreen("starting");
              clearTimeout(timer.current);
              timer.current = window.setTimeout(() => setScreen("prompt"), 350);
            }}
          />
        </PanelBarGroup>
      </PanelBar>
      <div className="terminal-view">
      <div ref={view} className="terminal-screen" role="group" aria-label="Terminal" tabIndex={0}>
        {!blank && screen === "output" && output(shell).map((line, index) => (
          <div key={index}>
            <Pieces line={line} />
          </div>
        ))}
        {!blank && !ended && (
          <div>
            <Pieces line={prompt(shell)} />
            <i className="terminal-cursor" />
          </div>
        )}
        {!blank && ended && screen === "output" && (
          <div>
            <Pieces line={prompt(shell, "exit")} />
          </div>
        )}
      </div>
      </div>
      {text && (
        <div className="terminal-note" role="status">
          {text}
        </div>
      )}
    </div>
  );
}
