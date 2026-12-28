// Written text on Mission Control's pages: a brief, a description, a comment. All of it is 14px on
// 20px lines, its code 12px, whatever headings it has.
import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { StateIcon } from "./StateIcon";
import "./MissionControlProse.css";

export function Prose({ source }: { source: string }) {
  return (
    <div className="mc-prose" data-prose="">
      <Markdown
        remarkPlugins={[remarkGfm]}
        components={{
          // A list of tasks shows how each one stands, as the Objectives tab does.
          input: ({ checked }) => (
            <StateIcon state={checked ? "passed" : "waiting"} label={checked ? "Checked" : "Not checked"} />
          ),
        }}
      >
        {source}
      </Markdown>
    </div>
  );
}
