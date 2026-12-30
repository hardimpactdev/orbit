import add from "@/assets/superhero/add.svg?raw";
import arrowUp from "@/assets/superhero/arrow-up.svg?raw";
import check from "@/assets/superhero/check.svg?raw";
import chevronDown from "@/assets/superhero/chevron-down.svg?raw";
import chevronRight from "@/assets/superhero/chevron-right.svg?raw";
import clean from "@/assets/superhero/clean.svg?raw";
import clearCircle from "@/assets/superhero/clear-circle.svg?raw";
import close from "@/assets/superhero/close.svg?raw";
import code from "@/assets/superhero/code.svg?raw";
import copy from "@/assets/superhero/copy.svg?raw";
import errorCircle from "@/assets/superhero/error-circle.svg?raw";
import fileCode from "@/assets/superhero/file-code.svg?raw";
import list from "@/assets/superhero/list.svg?raw";
import play from "@/assets/superhero/play.svg?raw";
import plug from "@/assets/superhero/plug.svg?raw";
import refresh from "@/assets/superhero/refresh.svg?raw";
import search from "@/assets/superhero/search.svg?raw";
import spinner from "@/assets/superhero/spinner.svg?raw";
import terminalWindow from "@/assets/superhero/terminal-window.svg?raw";

// The superheroicons 16/solid glyphs the lab's MCP panel draws (`superhero/<name>.svg`),
// bundled so standalone mode needs no host assets.
const glyphs = {
  add,
  "arrow-up": arrowUp,
  check,
  "chevron-down": chevronDown,
  "chevron-right": chevronRight,
  clean,
  "clear-circle": clearCircle,
  close,
  code,
  copy,
  "error-circle": errorCircle,
  "file-code": fileCode,
  list,
  play,
  plug,
  refresh,
  search,
  spinner,
  "terminal-window": terminalWindow,
} as const;

export type Glyph = keyof typeof glyphs;

export function Icon({ name }: { name: Glyph }) {
  return (
    <span
      aria-hidden="true"
      className="icon"
      data-glyph={name}
      dangerouslySetInnerHTML={{ __html: glyphs[name] }}
    />
  );
}
