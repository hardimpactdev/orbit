// The Files panel, ported from GPUI `conn-panel-files`. The "Files" tab draws the tree; each file and
// each Orbit document opens as its own right-panel tab (Panel.tsx). Conn's toolbar pills and the
// controls that float over a file stand in the lab's shared bar.
import {
  Fragment,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
  type RefObject,
} from "react";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { MarkdownText } from "../../../lab-ios/src/components/Markdown";
import { Icon } from "./Icon";
import { LabProjectContext, useHasProject } from "./LabProjectContext";
import { useLabChoice, useLabRoute, writeChoice } from "./labState";
import { MermaidChart, chartTitle, type ChartControls } from "./MermaidChart";
import {
  PanelBar,
  PanelBarButton,
  PanelBarFloat,
  PanelBarGroup,
  PanelBarSearch,
  PanelBarText,
  panelBarView,
  useFloatClearOfScrollbar,
} from "./PanelBar";
import { ZedFileIcon, ZedFolderIcon } from "./ZedIcon";
import {
  definitionFor,
  fileDocuments,
  fileImages,
  fileSources,
  type FileLocation,
  type FileSelection,
  iconShowcaseFiles,
  isIgnored,
  orbitDocument,
  scratchFolder,
  scratchSources,
} from "./filesFixture";
import "./FilesPanel.css";

export {
  walkthroughReveal,
  walkthroughStart,
  type FileLocation,
  type FileSelection,
} from "./filesFixture";

type Entry = { path: string; name: string; dir: boolean };

const parentOf = (path: string) => (path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : "");
const nameOf = (path: string) => path.split("/").at(-1)!;
function ancestors(path: string) {
  const parts = path.split("/");
  return parts.slice(1).map((_, i) => parts.slice(0, i + 1).join("/"));
}

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
type Workspace = { folders: ReadonlySet<string>; entries: readonly Entry[]; sources: Record<string, string> };
function workspaceOf(sources: Record<string, string>, others: readonly string[] = []): Workspace {
  const files = [...Object.keys(sources), ...others];
  const folders = new Set(files.flatMap(ancestors));
  return {
    folders,
    entries: [
      ...[...folders].map((path) => ({ path, name: nameOf(path), dir: true })),
      ...files.map((path) => ({ path, name: nameOf(path), dir: false })),
    ],
    sources,
  };
}
const projectWorkspace = workspaceOf(fileSources, [...Object.keys(fileImages), ...fileDocuments, ...iconShowcaseFiles]);
const scratchWorkspace = workspaceOf(scratchSources);
/** A folder's children: folders first, then by name (`compare_entries`, `breadcrumb_children`). */
function childrenOf({ entries }: Workspace, dir: string) {
  return entries
    .filter((entry) => parentOf(entry.path) === dir)
    .sort((a, b) => Number(b.dir) - Number(a.dir) || collator.compare(a.name, b.name));
}

type Row = Entry & { depth: number; expanded: boolean };
/** `FileTreeState::visible_rows`: expanded folders, or every match with its folders while searching. */
function visibleRows(workspace: Workspace, expanded: ReadonlySet<string>, query: string) {
  const needle = query.trim().toLowerCase();
  const matches = needle ? workspace.entries.filter((e) => e.path.toLowerCase().includes(needle)) : [];
  const shown = new Set(matches.flatMap((e) => [e.path, ...ancestors(e.path)]));
  const rows: Row[] = [];
  const walk = (dir: string, depth: number) => {
    for (const entry of childrenOf(workspace, dir)) {
      if (needle && !shown.has(entry.path)) continue;
      const open = entry.dir && (needle ? matches.some((m) => m.path.startsWith(entry.path + "/")) : expanded.has(entry.path));
      rows.push({ ...entry, depth, expanded: open });
      if (open) walk(entry.path, depth + 1);
    }
  };
  walk("", 0);
  return rows;
}

type PreviewKind = "text" | "markdown" | "mermaid" | "table" | "html" | "pdf" | "image";
function previewKind(path: string): PreviewKind {
  const ext = path.toLowerCase().split(".").at(-1);
  if (["md", "mdx", "markdown", "mdown", "mkd"].includes(ext!)) return "markdown";
  if (ext === "mmd" || ext === "mermaid") return "mermaid";
  if (ext === "csv" || ext === "tsv") return "table";
  if (ext === "html" || ext === "htm") return "html";
  if (ext === "pdf") return "pdf";
  if (path in fileImages) return "image";
  return "text";
}
const hasRenderedView = (kind: PreviewKind) => kind === "markdown" || kind === "mermaid" || kind === "table";

const MAX_TABLE_ROWS = 1000;
/** `file_kind::parse_delimited`: a quoted field may hold the delimiter, line breaks and `""`. */
function parseDelimited(source: string, delimiter: string) {
  const rows: string[][] = [];
  let row: string[] = [];
  const field = new RegExp(`"((?:[^"]|"")*)"|([^${delimiter}\\r\\n]*)`, "y");
  for (let at = 0; at < source.length && rows.length < MAX_TABLE_ROWS; ) {
    field.lastIndex = at;
    const match = field.exec(source)!;
    row.push(match[1]?.replaceAll('""', '"') ?? match[2]!);
    at = field.lastIndex;
    if (source[at] === delimiter) {
      at += 1;
      continue;
    }
    at += source.startsWith("\r\n", at) ? 2 : 1;
    rows.push(row);
    row = [];
  }
  return rows;
}

/** Whether charts open drawn, and word wrap, follow the user from file to file (`view_prefs.rs`).
 *  Markdown and tables always open rendered. */
type ViewPrefs = { mermaidPreview: boolean; wordWrap: boolean };
type NavigatorPrefs = { open: boolean; width: number };
function readStored<T>(key: string, fallback: T): T {
  try {
    return { ...fallback, ...(JSON.parse(localStorage.getItem(key) ?? "null") as Partial<T> | null) };
  } catch {
    return fallback;
  }
}
function store(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    /* Keep the choice in memory when storage is unavailable. */
  }
}
const viewKey = "conn.gpui-lab.files-view";
const navigatorKey = "conn.gpui-lab.files-navigator";
const NAVIGATOR_MIN = 160;
const NAVIGATOR_MAX = 560;

/** `file_path::mention`: a Markdown link to the workspace path. */
function mention(path: string) {
  const label = nameOf(path).replace(/[\\[\]]/g, "\\$&");
  return `[${label}](${path.split("/").map(encodeURIComponent).join("/").replaceAll("%5B", "[").replaceAll("%5D", "]")})`;
}
/** "Add to chat" puts the mention at the end of the composer's draft. */
function addToChat(text: string) {
  const composer = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]');
  if (!composer) return;
  const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
  const draft = composer.value;
  setValue.call(composer, draft && !/\s$/.test(draft) ? draft + " " + text : draft + text);
  composer.dispatchEvent(new Event("input", { bubbles: true }));
  composer.focus();
}

// Pierre Icons, the set on diffs.com/icons (see pierreIcons.ts).
function FileTypeIcon({ path }: { path: string; muted?: boolean }) {
  return (
    <span className="lf-file-icon">
      <ZedFileIcon path={path} />
    </span>
  );
}

/** A text selection can start inside a syntax span. Measure offsets within its source line. */
function sourcePoint(node: Node, offset: number, editor: HTMLElement) {
  const element = node.nodeType === Node.TEXT_NODE ? node.parentElement : (node as Element);
  const line = element?.closest<HTMLElement>("[data-source-line]");
  if (!line || !editor.contains(line)) return undefined;
  const prefix = document.createRange();
  prefix.selectNodeContents(line);
  prefix.setEnd(node, offset);
  return { line: Number(line.dataset.sourceLine), column: prefix.toString().length };
}
function readSelection(path: string, lines: string[], editor: HTMLElement): FileSelection | null {
  const browserSelection = window.getSelection();
  if (!browserSelection?.rangeCount || browserSelection.isCollapsed) return null;
  const range = browserSelection.getRangeAt(0);
  const a = sourcePoint(range.startContainer, range.startOffset, editor);
  const b = sourcePoint(range.endContainer, range.endOffset, editor);
  if (!a || !b) return null;
  const excerpt = lines.slice(a.line - 1, b.line);
  excerpt[excerpt.length - 1] = excerpt.at(-1)!.slice(0, b.column);
  excerpt[0] = excerpt[0]!.slice(a.column);
  const text = excerpt.join("\n");
  if (!text) return null;
  return { path, start: a.line, end: b.column === 0 && b.line > a.line ? b.line - 1 : b.line, text };
}

// Run the tokenizer once per opened fixture. Offset-preserving text nodes keep browser selections exact.
const syntax =
  /(?<comment>\/\/.*$|\/\*.*?\*\/)|(?<string>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|(?<variable>\$[\w]+)|(?<keyword>\b(?:class|const|declare|else|extends|final|from|function|if|import|interface|let|namespace|new|private|public|readonly|return|type|use|export|false|null|true)\b)|(?<tag><\/?[\w-]+)|(?<type>\b[A-Z][\w]*\b)|(?<number>\b\d+(?:\.\d+)?\b)|(?<call>\b\w+(?=\())/g;
function tokensFor(line: string) {
  const tokens: { offset: number; text: string; kind?: string | undefined }[] = [];
  let end = 0;
  for (const token of line.matchAll(syntax)) {
    if (token.index > end) tokens.push({ offset: end, text: line.slice(end, token.index) });
    const kind = Object.keys(token.groups!).find((name) => token.groups![name] !== undefined);
    tokens.push({ offset: token.index, text: token[0], kind });
    end = token.index + token[0].length;
  }
  if (end < line.length) tokens.push({ offset: end, text: line.slice(end) });
  return tokens;
}

const treeStates = [
  "files",
  "loading",
  "error",
  "empty folder",
  "connecting",
  "waiting for the folder",
  "no thread",
  "folder refused",
] as const;
const previewStates = ["file", "loading", "error", "truncated", "lines changed"] as const;
/** What the tree waits for; without a folder there is no explorer beside a file either. */
const waiting: Record<string, string> = {
  connecting: "Connecting to this thread's server…",
  "waiting for the folder": "Waiting for this thread's folder…",
  "no thread": "Open a thread to browse its files.",
  "folder refused": "This thread's folder binding is not valid.",
};
const orbitErrors: Record<string, string> = {
  "not found": "This Orbit document does not exist. It may have been archived or deleted.",
  unreachable: "The Orbit Hub is unreachable: connection refused",
};
/** One file of each kind, for the inspector. */
const scratchSamples: Record<string, string | null> = {
  tree: null,
  code: "check-links.sh",
  Markdown: "notes/release-plan.md",
  table: "visits.csv",
  "Orbit document": orbitDocument.file,
  "missing file": "notes/budget.md",
};
const projectSamples: Record<string, string | null> = {
  tree: null,
  code: "app/Models/Order.php",
  Markdown: "README.md",
  table: "database/orders.csv",
  "long table": "database/order_items.csv",
  diagram: "docs/flows/order/place.mmd",
  image: "public/images/logo.png",
  "web page": "public/welcome.html",
  PDF: "docs/invoice.pdf",
  "Orbit document": orbitDocument.file,
  "missing file": "app/Models/Invoice.php",
};
const retryTree = () =>
  writeChoice(
    { kind: "choice", section: "Files", key: "tree", label: "Tree", options: treeStates, fallback: "files" },
    "files",
  );

type RowMenu = { path: string; x: number; y: number };
type CrumbMenu = { root: string; directory: string; x: number; y: number };

/** Closes a floating menu on a press outside it (`on_mouse_down_out`), but not on its own trigger. */
function useDismiss(open: boolean, close: () => void, ref: RefObject<HTMLElement | null>) {
  // Listens for document presses outside the open menu
  useEffect(() => {
    if (!open) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target as Element;
      if (ref.current?.contains(target) || target.closest?.("[data-menu-trigger]")) return;
      close();
    };
    document.addEventListener("pointerdown", onDown, true);
    // A press in a chart's frame only takes the focus away.
    window.addEventListener("blur", close);
    return () => {
      document.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("blur", close);
    };
  }, [open, close, ref]);
}

function MenuItem({ icon, label, onClick, current, trailing, muted }: {
  icon: ReactNode;
  label: string;
  onClick: () => void;
  current?: boolean;
  trailing?: boolean;
  muted?: boolean;
}) {
  return (
    <button
      type="button"
      className="lf-menu-item"
      data-current={current || undefined}
      data-muted={muted || undefined}
      onClick={onClick}
    >
      {icon}
      <span>{label}</span>
      {trailing && (
        <span className="lf-menu-trailing">
          <Icon name="chevron-right" />
        </span>
      )}
    </button>
  );
}

export function FilesPanel({
  file,
  reveal,
  onOpen,
  onAddSelection,
}: {
  /** The open file tab's path, or null for the Files tree tab. */
  file: string | null;
  reveal?: FileLocation | undefined;
  onOpen: (location: FileLocation | null) => void;
  onAddSelection: (selection: FileSelection) => void;
}) {
  const ownProject = useContext(LabProjectContext);
  const hasProject = useHasProject();
  const workspace = hasProject ? projectWorkspace : scratchWorkspace;
  const { folders, sources } = workspace;
  /** The name of the folder the agent runs in: the project's, or that of a thread without one. */
  const project = !hasProject ? scratchFolder : ownProject === "No project" ? "orders" : ownProject;
  const samples = hasProject ? projectSamples : scratchSamples;
  const treeState = useLabChoice("Files", "tree", "Tree", treeStates);
  const isOrbit = file === orbitDocument.file;
  const previewState = useLabChoice("Files", "preview", "File", previewStates, "file", !!file && !isOrbit);
  const orbitState = useLabChoice("Files", "orbit", "Orbit document", ["read", "loading", "refreshing", "not found", "unreachable"], "read", isOrbit);
  const folderMenu = useLabChoice("Files", "folder", "Folder menu", ["files", "loading", "error"], "files", !!file && !isOrbit);
  const local = useLabChoice("Files", "machine", "Files are on", ["this Mac", "node-2"]) === "this Mac";
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [selected, setSelected] = useState<string | null>(null);
  const [shownFile, setShownFile] = useState<string | null>(null);
  const [prefs, setPrefs] = useState(() => readStored<ViewPrefs>(viewKey, { mermaidPreview: false, wordWrap: false }));
  const [renderPreview, setRenderPreview] = useState(false);
  const [navigator, setNavigator] = useState(() => readStored<NavigatorPrefs>(navigatorKey, { open: true, width: 256 }));
  const [copied, setCopied] = useState(false);
  const [selection, setSelection] = useState<FileSelection | null>(null);
  const [rowMenu, setRowMenu] = useState<RowMenu | null>(null);
  const [crumbMenu, setCrumbMenu] = useState<CrumbMenu | null>(null);
  const editor = useRef<HTMLDivElement>(null);
  const split = useRef<HTMLDivElement>(null);
  const rowMenuRef = useRef<HTMLDivElement>(null);
  const crumbMenuRef = useRef<HTMLDivElement>(null);
  const crumbScroll = useRef<HTMLDivElement>(null);
  const chart = useRef<ChartControls>(null);
  const [zoom, setZoom] = useState<number | null>(null);
  const [queueOpen, setQueueOpen] = useState(false);
  const [annotating, setAnnotating] = useState(false);
  useLabRoute(
    "Files",
    "view",
    "Open",
    Object.keys(samples),
    Object.keys(samples).find((name) => samples[name] === file) ?? "",
    (name) => onOpen(samples[name] ? { path: samples[name], start: 0, end: 0 } : null),
  );

  // A plain open (tree, tab) has no `start`; a source link or definition reveals its lines.
  const revealed =
    reveal && reveal.path === file && new URLSearchParams(location.search).has("start") ? reveal : null;
  const showing = file && `${file}:${revealed ? `${revealed.start}-${revealed.end}` : ""}`;

  // `open_file`: a newly shown file expands its folders, is selected, and opens in its own view.
  // Lines are only in the source, so a link to them opens that.
  if (showing !== shownFile) {
    setShownFile(showing);
    setCrumbMenu(null);
    setSelection(null);
    setCopied(false);
    setZoom(null);
    setQueueOpen(false);
    setAnnotating(false);
    if (file) {
      const opens = previewKind(isOrbit ? orbitDocument.path : file);
      setRenderPreview(!revealed && (opens === "mermaid" ? prefs.mermaidPreview : hasRenderedView(opens)));
      if (!isOrbit) {
        setExpanded(new Set([...expanded, ...ancestors(file)]));
        setSelected(file);
      }
    }
  }

  const kind = file ? previewKind(isOrbit ? orbitDocument.path : file) : "text";
  const rootless = treeState in waiting && treeState !== "connecting";
  const known = !!file && (file in sources || (hasProject && (file in fileImages || fileDocuments.has(file))));
  const failure = isOrbit
    ? orbitErrors[orbitState]
    : treeState === "folder refused"
      ? waiting[treeState]
      : previewState === "error" || rootless
        ? "Not connected to server."
        : known
          ? undefined
          : "This file does not exist.";
  const loading = isOrbit ? orbitState === "loading" : previewState === "loading";
  const preview =
    !file ? "empty" : failure ? "error" : loading ? "loading" : kind === "pdf" ? "document" : kind === "image" ? "image" : "loaded";
  const truncated = previewState === "truncated" && !isOrbit;
  const linesChanged = previewState === "lines changed" && !isOrbit;
  const source = isOrbit
    ? `${orbitDocument.before}\n![${orbitDocument.picture.name}](receipt-mark.png)\n\n${orbitDocument.after}`
    : file && file in sources
      ? sources[file]!
      : "";
  const lines = useMemo(() => source.replace(/\n$/, "").split("\n"), [source]);
  const code = useMemo(() => lines.map(tokensFor), [lines]);
  const rendered = hasRenderedView(kind) && renderPreview;
  const highlight = linesChanged ? null : revealed;
  const drawn = preview === "loaded" && rendered && kind === "mermaid" && !truncated;
  const activeSelection = selection?.path === file ? selection : null;

  function savePrefs(next: ViewPrefs) {
    setPrefs(next);
    store(viewKey, next);
  }
  function saveNavigator(next: NavigatorPrefs) {
    setNavigator(next);
    store(navigatorKey, next);
  }
  function openFile(path: string) {
    setSelected(path);
    setRowMenu(null);
    setCrumbMenu(null);
    onOpen({ path, start: 0, end: 0 });
  }
  /** `reveal_folder`: show the tree with the folder and its parents expanded, and select it. */
  function revealFolder(folder: string) {
    setCrumbMenu(null);
    setExpanded(new Set([...expanded, ...ancestors(folder), ...(folder ? [folder] : [])]));
    if (folder) setSelected(folder);
    onOpen(null);
  }

  // Scrolls the DOM viewport so a revealed range starts two rows below the top
  useLayoutEffect(() => {
    const viewport = editor.current;
    if (!viewport) return;
    const first = highlight && viewport.querySelector<HTMLElement>(`[data-row="${highlight.start}"]`);
    if (!first) {
      viewport.scrollTop = 0;
      return;
    }
    viewport.scrollTop = Math.max(0, first.offsetTop - 2 * first.offsetHeight);
  }, [file, highlight?.start, highlight?.end, preview, rendered]);

  // Reads browser text selections in the source view
  useEffect(() => {
    function read() {
      if (!file || !editor.current) return;
      setSelection(readSelection(file, lines, editor.current));
    }
    document.addEventListener("selectionchange", read);
    return () => document.removeEventListener("selectionchange", read);
  }, [file, lines]);

  // Clears the Copied check after 1.2 s (`show_copied`)
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1200);
    return () => clearTimeout(timer);
  }, [copied]);

  // Keeps a long breadcrumb trail scrolled to its end and its edge fades aligned with the DOM scroll
  useLayoutEffect(() => {
    const scroller = crumbScroll.current;
    if (!scroller) return;
    const sync = () => {
      scroller.toggleAttribute("data-fade-start", scroller.scrollLeft > 0.5);
      scroller.toggleAttribute("data-fade-end", scroller.scrollWidth - scroller.clientWidth - scroller.scrollLeft > 1);
    };
    let atEnd = true;
    const scrolled = () => {
      atEnd = scroller.scrollWidth - scroller.clientWidth - scroller.scrollLeft < 1;
      sync();
    };
    // A control that joins the bar takes room from the path; the file's name stays in view.
    const resized = () => {
      if (atEnd) scroller.scrollLeft = scroller.scrollWidth;
      sync();
    };
    resized();
    scroller.addEventListener("scroll", scrolled, { passive: true });
    const observer = new ResizeObserver(resized);
    observer.observe(scroller);
    return () => {
      observer.disconnect();
      scroller.removeEventListener("scroll", scrolled);
    };
  }, [file]);

  useFloatClearOfScrollbar(editor, !file);

  useDismiss(!!rowMenu, () => setRowMenu(null), rowMenuRef);
  useDismiss(!!crumbMenu, () => setCrumbMenu(null), crumbMenuRef);

  const rows = useMemo(() => visibleRows(workspace, expanded, query), [workspace, expanded, query]);
  const treeLoaded = treeState === "files";
  const knownFolders = treeLoaded ? [...folders] : [];
  const allExpanded = knownFolders.length > 0 && knownFolders.every((f) => expanded.has(f));

  const refreshing = treeState === "loading";
  const treeToolbar = (
    <PanelBar label="Files toolbar">
      <PanelBarSearch label="Search files" value={query} onChange={setQuery} />
      <PanelBarGroup>
        <PanelBarButton
          icon="refresh"
          label={refreshing ? "Refreshing…" : "Refresh files"}
          data-spinning={refreshing || undefined}
          onClick={() => {
            if (treeState === "error") retryTree();
          }}
        />
        {knownFolders.length > 0 && (
          <PanelBarButton
            icon={allExpanded ? "chevrons-down-up" : "chevrons-up-down"}
            label={allExpanded ? "Collapse all folders" : "Expand all folders"}
            onClick={() => setExpanded(allExpanded ? new Set() : new Set(folders))}
          />
        )}
      </PanelBarGroup>
    </PanelBar>
  );

  let treeBody: ReactNode;
  if (waiting[treeState]) treeBody = <p className="lf-status">{waiting[treeState]}</p>;
  else if (treeState === "loading") treeBody = <p className="lf-status lf-status-loading">Loading files…</p>;
  else if (treeState === "error")
    treeBody = (
      <button type="button" className="lf-tree-error" aria-label="Retry loading files" onClick={retryTree}>
        Could not reach the server. Click to retry.
      </button>
    );
  else if (treeState === "empty folder" || (!rows.length && !query.trim()))
    treeBody = <p className="lf-message">This folder is empty.</p>;
  else if (!rows.length) treeBody = <p className="lf-status">No matching files.</p>;
  else
    treeBody = rows.map((row) => (
      <button
        key={row.path}
        type="button"
        className="lf-row"
        aria-label={row.name}
        aria-expanded={row.dir ? row.expanded : undefined}
        data-selected={selected === row.path || undefined}
        data-ignored={isIgnored(row.path) || undefined}
        style={{ paddingLeft: `calc(${16 + row.depth * 19}px - var(--control-inset))` }}
        draggable
        onDragStart={(event) => {
          // The chip that follows the pointer toward the composer (`MentionDragPreview`).
          event.dataTransfer.setData("text/plain", mention(row.path));
          const chip = document.createElement("div");
          chip.className = "lf-drag-chip";
          chip.textContent = row.name;
          document.querySelector(".lab-files")!.append(chip);
          event.dataTransfer.setDragImage(chip, 0, 0);
          requestAnimationFrame(() => chip.remove());
        }}
        onContextMenu={(event) => {
          event.preventDefault();
          setRowMenu({ path: row.path, x: event.clientX, y: event.clientY });
        }}
        onClick={() => {
          if (!row.dir) return openFile(row.path);
          if (query.trim()) return;
          const next = new Set(expanded);
          if (next.has(row.path)) next.delete(row.path);
          else next.add(row.path);
          setExpanded(next);
        }}
      >
        <span className="lf-slot">
          {row.dir ? (
            <span className="lf-file-icon">
              <ZedFolderIcon path={row.path} open={!!row.expanded} />
            </span>
          ) : (
            <FileTypeIcon path={row.path} />
          )}
        </span>
        <span className="lf-name">{row.name}</span>
      </button>
    ));
  const treeColumn = (
    <div className="lf-tree" role="group" aria-label="File tree">
      {treeBody}
    </div>
  );

  const rowMenuCard = rowMenu && (
    <div
      ref={rowMenuRef}
      className="lf-menu lf-row-menu"
      role="menu"
      aria-label="File actions"
      style={{ left: Math.min(rowMenu.x, innerWidth - 228), top: Math.min(rowMenu.y, innerHeight - 330) }}
    >
      {/* These need the file on this Mac. */}
      {local && (
        <>
          <MenuItem label="Open" icon={<Icon name="external-link" />} onClick={() => setRowMenu(null)} />
          <MenuItem label="Reveal in Finder" icon={<Icon name="folder" />} onClick={() => setRowMenu(null)} />
          <div className="lf-menu-separator" />
        </>
      )}
      {(
        [
          ["Copy relative path", rowMenu.path],
          ["Copy full path", `~/${hasProject ? "apps/" : ""}${project}/${rowMenu.path}`],
          ["Copy mention", mention(rowMenu.path)],
        ] as const
      ).map(([label, text]) => (
        <MenuItem
          key={label}
          label={label}
          icon={<Icon name="copy" />}
          onClick={() => {
            void copyFeedText(text);
            setRowMenu(null);
          }}
        />
      ))}
      <MenuItem
        label="Add to chat"
        icon={<Icon name="comment-text" />}
        onClick={() => {
          addToChat(mention(rowMenu.path));
          setRowMenu(null);
        }}
      />
    </div>
  );

  if (!file)
    return (
      <div className="lab-files" aria-label="Workspace files">
        {treeToolbar}
        {treeColumn}
        {rowMenuCard}
      </div>
    );

  const crumbs = [
    { label: project, path: "", isFile: false },
    ...file.split("/").map((label, i, parts) => ({
      label,
      path: parts.slice(0, i + 1).join("/"),
      isFile: i === parts.length - 1,
    })),
  ];

  let crumbMenuCard: ReactNode = null;
  if (crumbMenu) {
    const parent = parentOf(crumbMenu.directory);
    const canGoBack =
      crumbMenu.directory !== crumbMenu.root &&
      (crumbMenu.root === "" || parent === crumbMenu.root || parent.startsWith(crumbMenu.root + "/"));
    const children = childrenOf(workspace, crumbMenu.directory);
    crumbMenuCard = (
      <div
        ref={crumbMenuRef}
        className="lf-menu lf-crumb-menu"
        role="menu"
        aria-label="Folder contents"
        style={{ left: crumbMenu.x - 8, top: crumbMenu.y + 14 }}
      >
        {canGoBack && (
          <>
            <MenuItem
              label={"Back to " + (parent ? nameOf(parent) : project)}
              icon={<Icon name="arrow-left" />}
              onClick={() => setCrumbMenu({ ...crumbMenu, directory: parent })}
            />
            <div className="lf-menu-separator" />
          </>
        )}
        {folderMenu === "loading" ? (
          <p className="lf-menu-status">Loading folder…</p>
        ) : folderMenu === "error" ? (
          <MenuItem
            label="Retry loading folder"
            icon={<Icon name="refresh" />}
            onClick={() =>
              writeChoice(
                { kind: "choice", section: "Files", key: "folder", label: "Folder menu", options: [], fallback: "files" },
                "files",
              )
            }
          />
        ) : children.length ? (
          children.map((child) => (
            <MenuItem
              key={child.path}
              label={child.name}
              icon={child.dir ? <ZedFolderIcon path={child.path} open={false} /> : <FileTypeIcon path={child.path} />}
              trailing={child.dir}
              muted={isIgnored(child.path)}
              current={!child.dir && child.path === file}
              onClick={() =>
                child.dir ? setCrumbMenu({ ...crumbMenu, directory: child.path }) : openFile(child.path)
              }
            />
          ))
        ) : (
          <p className="lf-menu-status">This folder is empty.</p>
        )}
      </div>
    );
  }

  const opensInBrowser = (kind === "html" && preview === "loaded") || preview === "document";
  const switchControl = renderPreview
    ? { icon: "code", label: "Show source" }
    : kind === "markdown"
      ? { icon: "show", label: "Preview Markdown" }
      : kind === "mermaid"
        ? { icon: "show", label: "Preview Mermaid" }
        : { icon: "table", label: "Show table" };
  // What changes or takes the content floats over it, in Conn's order (`render_file_controls`).
  const contentTools = [
    opensInBrowser && <PanelBarButton key="browser" icon="globe" label="Open file in browser" />,
    activeSelection && (
      <PanelBarButton
        key="selection"
        icon="attach"
        label="Add selection"
        onMouseDown={(event) => event.preventDefault()}
        onClick={() => onAddSelection(activeSelection)}
      />
    ),
    drawn && zoom !== null && (
      <PanelBarButton
        key="annotations"
        icon="comment-text"
        label="Annotations"
        data-tip="Annotations (⌘⇧A to annotate)"
        data-on={annotating || undefined}
        aria-expanded={queueOpen}
        onClick={() => setQueueOpen(!queueOpen)}
      />
    ),
    preview === "loaded" && hasRenderedView(kind) && (
      <PanelBarButton
        key="view"
        icon={switchControl.icon}
        label={switchControl.label}
        onClick={() => {
          setRenderPreview(!renderPreview);
          setZoom(null);
          setQueueOpen(false);
          setAnnotating(false);
          // Only a chart's view is remembered; Markdown and tables switch the open file alone.
          if (kind === "mermaid") savePrefs({ ...prefs, mermaidPreview: !renderPreview });
        }}
      />
    ),
    preview === "loaded" && !rendered && (
      <PanelBarButton
        key="wrap"
        icon="wrap-lines"
        label={prefs.wordWrap ? "Disable word wrap" : "Enable word wrap"}
        aria-pressed={prefs.wordWrap}
        onClick={() => savePrefs({ ...prefs, wordWrap: !prefs.wordWrap })}
      />
    ),
    preview === "loaded" && (
      <PanelBarButton
        key="copy"
        icon={copied ? "check" : "copy"}
        label={copied ? "Copied" : "Copy contents"}
        onClick={async () => {
          if (await copyFeedText(source)) setCopied(true);
        }}
      />
    ),
  ].filter((button) => !!button);
  // What is about the file or the panel stays in the bar.
  const fileActions = isOrbit ? (
    <PanelBarButton
      icon="refresh"
      label={orbitState === "loading" || orbitState === "refreshing" ? "Refreshing from Orbit…" : "Refresh from Orbit"}
      data-spinning={orbitState === "loading" || orbitState === "refreshing" || undefined}
    />
  ) : (
    <>
      <PanelBarButton
        icon="more-horizontal"
        label="More actions"
        aria-expanded={!!rowMenu}
        data-menu-trigger
        onClick={(event) => {
          const button = event.currentTarget.getBoundingClientRect();
          setRowMenu(rowMenu ? null : { path: file, x: button.right - 220, y: button.bottom + 4 });
        }}
      />
      {!rootless && (
        <PanelBarButton
          icon="file-tree"
          label={navigator.open ? "Hide file explorer" : "Show file explorer"}
          aria-expanded={navigator.open}
          onClick={() => saveNavigator({ ...navigator, open: !navigator.open })}
        />
      )}
    </>
  );
  const orbitRead = orbitState === "read" || orbitState === "refreshing";
  const title = drawn && file ? chartTitle(file, source) : null;

  let body: ReactNode;
  if (preview === "loading")
    body = <p className="lf-message lf-centered">{isOrbit ? "Loading Orbit document…" : `Loading ${file}…`}</p>;
  else if (preview === "error")
    body = (
      <p className="lf-message lf-centered lf-wide">
        {isOrbit ? failure : `Could not read ${file}: ${failure}`}
      </p>
    );
  else if (preview === "document")
    body = (
      <p className="lf-message lf-centered lf-wide">
        PDFs open in the Browser panel. Use “Open file in browser” above.
      </p>
    );
  else if (preview === "image")
    body = (
      <div className="lf-image">
        <img src={fileImages[file]} alt="" />
      </div>
    );
  else if (rendered && isOrbit)
    body = (
      <div className="lf-markdown panel-bar-flow">
        <MarkdownText markdown={orbitDocument.before} />
        <button type="button" className="lf-picture" aria-label={"Preview " + orbitDocument.picture.name}>
          <img src={orbitDocument.picture.src} alt="" />
        </button>
        <MarkdownText markdown={orbitDocument.after} />
      </div>
    );
  else if (rendered && kind === "mermaid")
    body = truncated ? (
      <p className="lf-message lf-wide">The file is too large to preview as a complete diagram.</p>
    ) : (
      <MermaidChart ref={chart} path={file} source={source} onZoom={setZoom} />
    );
  else if (rendered && kind === "markdown")
    body = (
      <div className="lf-markdown panel-bar-flow">
        <MarkdownText markdown={source} />
      </div>
    );
  else if (rendered) {
    const table = parseDelimited(source, file.endsWith(".tsv") ? "\t" : ",");
    const columns = Math.max(0, ...table.map((row) => row.length));
    body = !columns ? (
      <p className="lf-message lf-centered">This file is empty.</p>
    ) : (
      <div className="lf-table">
        {table.map((row, index) => (
          <div key={index} className="lf-table-row" data-header={index === 0 || undefined}>
            {Array.from({ length: columns }, (_, column) => (
              <span key={column}>{row[column] ?? ""}</span>
            ))}
          </div>
        ))}
        {table.length >= MAX_TABLE_ROWS && <p className="lf-table-note">Showing the first {MAX_TABLE_ROWS} rows.</p>}
      </div>
    );
  } else
    body = (
      <>
        {linesChanged && (
          <p className="lf-message">The requested lines are missing or their contents have changed.</p>
        )}
        {truncated && <p className="lf-message">File preview was truncated.</p>}
        <div className="lf-lines" data-wrap={prefs.wordWrap} aria-label={file}>
          {code.map((tokens, i) => {
            const line = i + 1;
            const revealed = !!highlight && line >= highlight.start && line <= highlight.end;
            return (
              <div className="lf-line" key={line} data-row={line} data-revealed={revealed || undefined}>
                <span className="lf-number" aria-hidden="true">
                  {line}
                </span>
                <code className="lf-source" data-source-line={line}>
                  {tokens.map(({ text, offset, kind: syntaxKind }) => {
                    const destination = definitionFor(file, text);
                    const content = syntaxKind ? (
                      <span key={offset} data-syntax={syntaxKind}>
                        {text}
                      </span>
                    ) : (
                      <Fragment key={offset}>{text}</Fragment>
                    );
                    if (!destination) return content;
                    // Command-click goes to the definition (`files_definition.rs`); nothing marks the symbol.
                    return (
                      <span
                        key={offset}
                        data-syntax={syntaxKind}
                        onClick={(event) => {
                          if (event.metaKey || event.ctrlKey) onOpen(destination);
                        }}
                      >
                        {text}
                      </span>
                    );
                  })}
                </code>
              </div>
            );
          })}
        </div>
      </>
    );

  const navigatorWidth = Math.min(Math.max(navigator.width, NAVIGATOR_MIN), NAVIGATOR_MAX);
  return (
    <div className="lab-files" aria-label="Workspace files">
      <div className="lf-file" ref={split}>
        <PanelBar label="File toolbar" className="lf-file-bar">
          <PanelBarGroup className="lf-path">
          {isOrbit ? (
            <>
              <span
                className="lf-orbit-title"
                role="group"
                aria-label={`${orbitDocument.project} · ${orbitRead ? `${orbitDocument.path} · rev ${orbitDocument.revision}` : `#${orbitDocument.entry}`}`}
              >
                <span>{orbitDocument.project} ·&nbsp;</span>
                <b>{orbitRead ? orbitDocument.path : `#${orbitDocument.entry}`}</b>
                {orbitRead && <span>&nbsp;· rev {orbitDocument.revision}</span>}
              </span>
              <PanelBarText className="lf-read-only" data-tip="Read-only">
                <Icon name="lock" />
                <span>Read-only</span>
              </PanelBarText>
            </>
          ) : (
          <div className="lf-crumbs" ref={crumbScroll} role="group" aria-label="File path">
            {crumbs.map((crumb, index) => (
              <Fragment key={crumb.path || "/"}>
                {crumb.isFile ? (
                  <span className="lf-crumb" data-file>
                    <span>{crumb.label}</span>
                  </span>
                ) : (
                  <button type="button" className="lf-crumb" onClick={() => revealFolder(crumb.path)}>
                    <span>{crumb.label}</span>
                  </button>
                )}
                {index < crumbs.length - 1 && (
                  <button
                    type="button"
                    className="lf-crumb-chevron"
                    aria-label={"Browse " + crumb.label}
                    data-open={crumbMenu?.root === crumb.path || undefined}
                    data-menu-trigger
                    onMouseDown={(event) => {
                      event.stopPropagation();
                      setCrumbMenu(
                        crumbMenu?.root === crumb.path
                          ? null
                          : { root: crumb.path, directory: crumb.path, x: event.clientX, y: event.clientY },
                      );
                    }}
                  >
                    <Icon name="chevron-right" />
                  </button>
                )}
              </Fragment>
            ))}
          </div>
          )}
          {title && (
            <>
              <span
                className="lf-chart-title"
                role="group"
                aria-label={`Flow ${title.kind}`}
                data-tip={`Flow ${title.kind}${title.status ? ", " + title.status : ""}. Click a step for details · ↑ ↓ move`}
              >
                <b>Flow</b>
                <code>{title.kind}</code>
              </span>
              {title.status && (
                <span className="lf-chart-status" data-status={title.status}>
                  {title.status}
                </span>
              )}
            </>
          )}
          </PanelBarGroup>
          <PanelBarGroup>{fileActions}</PanelBarGroup>
        </PanelBar>
        <div
          {...panelBarView(contentTools, "lf-viewport")}
        >
          {contentTools.length > 0 && <PanelBarFloat label="File content toolbar">{contentTools}</PanelBarFloat>}
          <div
            ref={editor}
            className="lf-preview"
            data-kind={preview === "loaded" && !rendered ? "source" : drawn ? "chart" : preview}
            role="group"
            aria-label="File preview"
            tabIndex={-1}
          >
            {body}
          </div>
          {drawn && queueOpen && (
            <div className="lf-annotations" role="group" aria-label="Annotations queue">
              <header>
                <span>Annotations</span>
                <button type="button" aria-label="Close annotations queue" onClick={() => setQueueOpen(false)}>
                  <Icon name="close" />
                </button>
              </header>
              <p>No annotations yet. Turn on Annotate, then click anywhere on the diagram.</p>
              <button
                type="button"
                role="switch"
                aria-checked={annotating}
                onClick={() => {
                  chart.current?.setAnnotating(!annotating);
                  setAnnotating(!annotating);
                }}
              >
                Annotate
                <i />
              </button>
            </div>
          )}
          {drawn && annotating && <div className="lf-annotating">Annotating diagram · click a step to comment</div>}
          {drawn && zoom !== null && (
            <PanelBarFloat label="Diagram zoom" at="bottom">
                <PanelBarButton icon="remove" label="Zoom out" data-tip="Zoom out (⌘−)" onClick={() => chart.current?.zoomOut()} />
                <span className="lf-zoom" role="status" aria-label={`Zoom ${zoom}%`}>
                  {zoom}%
                </span>
                <PanelBarButton icon="add" label="Zoom in" data-tip="Zoom in (⌘+)" onClick={() => chart.current?.zoomIn()} />
                <PanelBarButton icon="fit-scan" label="Fit diagram" data-tip="Fit diagram (⌘0)" onClick={() => chart.current?.fit()} />
            </PanelBarFloat>
          )}
        </div>
        {navigator.open && !rootless && !isOrbit && (
          <div className="lf-navigator" role="group" aria-label="File explorer" style={{ width: navigatorWidth } as CSSProperties}>
            {treeToolbar}
            {treeColumn}
            <div
              className="lf-navigator-resize"
              role="separator"
              aria-label="Resize file explorer"
              onPointerDown={(event) => {
                event.preventDefault();
                const handle = event.currentTarget;
                handle.setPointerCapture(event.pointerId);
                let width = navigatorWidth;
                const move = (e: PointerEvent) => {
                  const bounds = split.current!.getBoundingClientRect();
                  const max = Math.min(bounds.width * 0.45, NAVIGATOR_MAX);
                  width = Math.min(Math.max(bounds.right - e.clientX, Math.min(NAVIGATOR_MIN, max)), max);
                  setNavigator((current) => ({ ...current, width }));
                };
                const up = () => {
                  handle.removeEventListener("pointermove", move);
                  handle.removeEventListener("pointerup", up);
                  saveNavigator({ ...navigator, width });
                };
                handle.addEventListener("pointermove", move);
                handle.addEventListener("pointerup", up);
              }}
            />
          </div>
        )}
      </div>
      {crumbMenuCard}
      {rowMenuCard}
    </div>
  );
}
