// Written text on Mission Control's pages: a brief, a description, a comment. All of it is 14px on
// 20px lines, its code 12px, whatever headings it has.
import { createContext, useContext, useRef } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { StateToggle } from "./Field";
import { StateIcon } from "./StateIcon";
import "./MissionControlProse.css";

/** Turns the box of one task in the source: `- [ ]` to `- [x]`, or back. */
function turned(source: string, index: number) {
  let at = -1;
  return source.replace(/^(\s*(?:[-*+]|\d+[.)])\s+\[)([ xX])(?=\])/gm, (match, before: string, mark: string) =>
    ++at === index ? before + (mark === " " ? "x" : " ") : match,
  );
}

/** Turns a box of the text around it, or nothing where the text only shows. */
const Turn = createContext<((box: HTMLElement) => void) | undefined>(undefined);
// One component for every text: a new one on each render would lose the focus of the box.
const components: Components = {
  input({ checked = false }) {
    const turn = useContext(Turn);
    const label = checked ? "Checked" : "Not checked";
    return turn ? (
      <StateToggle checked={checked} label={label} onChange={turn} />
    ) : (
      <StateIcon state={checked ? "passed" : "waiting"} label={label} />
    );
  },
};

export function Prose({
  source,
  onChange,
}: {
  source: string;
  /** Makes the checkboxes of a task list work. Without it they only show how each task stands. */
  onChange?: (source: string) => void;
}) {
  const text = useRef<HTMLDivElement>(null);
  const turn = (box: HTMLElement) =>
    onChange!(turned(source, [...text.current!.querySelectorAll("[role=checkbox]")].indexOf(box)));
  return (
    <div className="mc-prose" data-prose="" ref={text}>
      <Turn value={onChange && turn}>
        <Markdown remarkPlugins={[remarkGfm]} components={components}>
          {source}
        </Markdown>
      </Turn>
    </div>
  );
}
