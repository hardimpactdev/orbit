import type { ButtonHTMLAttributes } from "react";
import orbit from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/orbit.svg?raw";
import mcp from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/mcp.svg?raw";
import conn from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/conn-mark.svg?raw";
import openai from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/openai.svg?raw";
import antigravity from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/antigravity.png";
import grok from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/grok.svg?raw";
import claude from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/claude.svg?raw";
import mergeQueue from "./icons/merge-queue.svg?raw";
import apple from "./device-icons/apple.svg?raw";
import android from "./device-icons/android.svg?raw";

// Include only the native 16px glyphs drawn by the mock.
const icons = import.meta.glob<string>(
  "../../../../../apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid/{arrow-down,fit-scan,whitespace,diff-split,diff-unified,git-controls,arrow-right,webhook,idea,clock,plug,keyboard,terminal-window,files,wrap-lines,copy,play,clean,forward,lock,edit,shield-off,chevron-up,maximize,minimize,desktop,panel-menu,chart,apps,briefcase,computer-mini,computer-studio,cloud,laptop,server,switch,merge,file-diff,file-code,file-search,file-text,fork,refresh,chevrons-down-up,chevron-left,fast,list-add,reply,shield-check,device-rotate,external-link,table,folder-open,folder-git,layers,agent,arrow-up,arrow-up-right,add,branch,chevron-right,compose,folder-add,list,microphone,panel-bottom,pull-request,pull-request-draft,pull-request-closed,settings,usage,search,filter,sidebar-left,sidebar-right,terminal,thinking,star,checklist,folder,chevron-down,attach,send,ai,check,database,close,theme,theme-dark,theme-light,reply-indent,delete,more-horizontal,error-circle,show,tool,scheduled,adjust,unplug,warning,link,thread,stop,info,help,circle-dot,pin,unpin,target,circle-dashed-dot,check-circle,clear-circle,pause,code,globe,file-tree,comment-text,arrow-left,chevrons-up-down,camera,home,package,phone,picture-in-picture,layout,power,remove,retry,spinner,type,user,users,activity,circle,circle-dashed,commit,cpu,react,route,shield,tag,workflow,memory,archive,download,upload,undo,history,file,rocket,snooze,snooze-off,diagnostics,disk}.svg",
  { eager: true, import: "default", query: "?raw" },
);
const byName = Object.fromEntries(
  Object.entries({
    ...icons,
    "mcp.svg": mcp,
    "openai.svg": openai,
    "orbit.svg": orbit,
    "conn-mark.svg": conn,
    "claude.svg": claude,
    "grok.svg": grok,
    // A draft of the lab: it still has to go into the icon library.
    "merge-queue.svg": mergeQueue,
    "apple.svg": apple,
    "android.svg": android,
  }).map(([path, svg]) => [path.split("/").pop()!.slice(0, -4), svg]),
);

/** An icon's SVG as the library has it. */
export const iconSource = (name: string) => byName[name] ?? "";

export function Icon({ name }: { name: string }) {
  if (name === "antigravity")
    return <img aria-hidden="true" className="icon" alt="" src={antigravity} />;
  return (
    <span
      aria-hidden="true"
      className="icon"
      data-glyph={name}
      dangerouslySetInnerHTML={{ __html: iconSource(name) }}
    />
  );
}
export function Tool({
  icon,
  label,
  showTooltip = true,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  icon: string;
  label: string;
  showTooltip?: boolean;
}) {
  return (
    <button
      type="button"
      className="tool"
      data-tip={showTooltip ? label : undefined}
      aria-label={label}
      {...props}
    >
      <Icon name={icon} />
    </button>
  );
}
