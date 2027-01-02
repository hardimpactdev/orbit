// The folders and documents of a project, as the Files panel's tree: a search in its bar, then a row each. Wide, a
// row also has its version and size.
import { useState } from "react";
import { ZedFileIcon, ZedFolderIcon } from "../../ZedIcon";
import {
  EmptyState,
  Failed,
  Filter,
  InlineIconButton,
  Loading,
  Menu,
  PanelBar,
  PanelBarButton,
  PanelBarGroup,
  PanelBarSearch,
  type MenuEntry,
} from "../shared";
import { MoreRows } from "./Dependencies";
import type { DocumentAction } from "./DocumentDialogs";
import { isArchived, pathOf, type DocumentEntry } from "./documentStore";

export const TREE_STATES = ["ready", "loading", "error", "empty", "more failed"] as const;
export type TreeState = (typeof TREE_STATES)[number];
/** The rows of the first page, in the state where the next one fails. */
const FIRST_PAGE = 6;

const byName = (a: DocumentEntry, b: DocumentEntry) =>
  a.kind === b.kind ? a.name.localeCompare(b.name, "en", { numeric: true }) : a.kind === "folder" ? -1 : 1;

interface Line {
  readonly entry: DocumentEntry;
  readonly depth: number;
  readonly archived: boolean;
}

export function DocumentTree({
  entries,
  state,
  onReady,
  current,
  expanded,
  onExpand,
  onOpen,
  onAct,
}: {
  entries: readonly DocumentEntry[];
  state: TreeState;
  onReady: () => void;
  /** The document that is open. */
  current: string;
  expanded: ReadonlySet<string>;
  onExpand: (folder: string, open: boolean) => void;
  onOpen: (id: string) => void;
  onAct: (action: DocumentAction) => void;
}) {
  const [search, setSearch] = useState("");
  const [show, setShow] = useState("");
  const [refreshing, setRefreshing] = useState(false);
  const words = search.trim().toLowerCase();

  // An entry shows when it is asked for itself, or stands above one that is
  const wanted = new Set<string>();
  for (const entry of entries) {
    const archived = isArchived(entries, entry);
    if (show === "Archived" ? !archived : !show && archived) continue;
    if (words && !pathOf(entries, entry.id).toLowerCase().includes(words)) continue;
    for (let step: DocumentEntry | undefined = entry; step; step = entries.find((above) => above.id === step!.parent))
      wanted.add(step.id);
  }
  const filtered = !!words || show === "Archived";
  const isOpen = (entry: DocumentEntry) => filtered || expanded.has(entry.id);
  const lines: Line[] = [];
  const walk = (parent: string | null, depth: number) => {
    for (const entry of entries.filter((child) => child.parent === parent && wanted.has(child.id)).sort(byName)) {
      lines.push({ entry, depth, archived: isArchived(entries, entry) });
      if (entry.kind === "folder" && isOpen(entry)) walk(entry.id, depth + 1);
    }
  };
  walk(null, 0);

  const refresh = () => {
    setRefreshing(true);
    setTimeout(() => {
      setRefreshing(false);
      if (state !== "ready") onReady();
    }, 600);
  };
  const cannotAdd = state === "error" || state === "loading";
  return (
    <section className="mcx-projects-tree" aria-label="Documents">
      <PanelBar label="Documents toolbar">
        <PanelBarSearch label="Search documents" value={search} onChange={setSearch} clearable />
        <PanelBarGroup>
          <Filter label="Archive state" icon="archive" value={show} all="Active" options={["Archived", "All"]} onChange={setShow} />
        </PanelBarGroup>
        <PanelBarGroup>
          <PanelBarButton
            icon="refresh"
            label={refreshing ? "Refreshing…" : "Refresh documents"}
            aria-busy={refreshing || undefined}
            onClick={refresh}
          />
          <Menu
            label="New document"
            entries={[
              { label: "Create folder", icon: "folder-add", disabled: cannotAdd, run: () => onAct({ kind: "create-folder" }) },
              { label: "New text file", icon: "file-text", disabled: cannotAdd, run: () => onAct({ kind: "create-text" }) },
              { label: "Upload file", icon: "upload", disabled: cannotAdd, run: () => onAct({ kind: "upload" }) },
            ]}
          >
            {(opener) => <PanelBarButton icon="add" label="New" {...opener} />}
          </Menu>
        </PanelBarGroup>
      </PanelBar>
      <div className="mcx-projects-rows">
        {state === "loading" ? (
          <Loading label="Loading documents…" />
        ) : state === "error" ? (
          <Failed
            title="Documents not loaded"
            message="Storage is unavailable. Try again after it recovers. (project_documents.storage_unavailable)"
            retry={onReady}
          />
        ) : !lines.length ? (
          filtered ? (
            <p className="mcx-projects-say">No documents match.</p>
          ) : (
            <EmptyState icon="file-text" title="No documents">
              Create a folder, write a note, or upload a file.
            </EmptyState>
          )
        ) : (
          <>
            <div className="mcx-projects-list side-list" role="group" aria-label="Document tree">
              {(state === "more failed" ? lines.slice(0, FIRST_PAGE) : lines).map((line) => (
                <TreeRow
                  key={line.entry.id}
                  {...line}
                  open={isOpen(line.entry)}
                  current={line.entry.id === current}
                  onPress={() => {
                    if (line.entry.kind === "file") onOpen(line.entry.id);
                    else if (!filtered) onExpand(line.entry.id, !expanded.has(line.entry.id));
                  }}
                  onOpen={onOpen}
                  onAct={onAct}
                />
              ))}
            </div>
            {state === "more failed" && <MoreRows fails shown={1} onMore={onReady} />}
          </>
        )}
      </div>
    </section>
  );
}

function TreeRow({
  entry,
  depth,
  archived,
  open,
  current,
  onPress,
  onOpen,
  onAct,
}: Line & {
  open: boolean;
  current: boolean;
  onPress: () => void;
  onOpen: (id: string) => void;
  onAct: (action: DocumentAction) => void;
}) {
  const [downloaded, setDownloaded] = useState(false);
  const isFolder = entry.kind === "folder";
  const version = entry.versions[0];
  const act = (label: string, icon: string, kind: "rename" | "move" | "archive" | "restore" | "remove"): MenuEntry => ({
    label,
    icon,
    ...(kind === "remove" && { danger: true }),
    run: () => onAct({ kind, id: entry.id }),
  });
  const entriesOfMenu: MenuEntry[] = [
    ...(isFolder
      ? []
      : [
          { label: "Edit / history", icon: "edit", run: () => onOpen(entry.id) },
          {
            label: "Download",
            icon: "download",
            run: () => {
              setDownloaded(true);
              setTimeout(() => setDownloaded(false), 1800);
            },
          },
          "separator" as const,
        ]),
    ...(archived
      ? [act("Restore", "undo", "restore")]
      : [act("Rename", "type", "rename"), act("Move", "folder-open", "move"), act("Archive", "archive", "archive")]),
    "separator",
    act("Remove permanently", "delete", "remove"),
  ];
  return (
    <div
      className="mcx-projects-row"
      data-current={current || undefined}
      data-archived={archived || undefined}
      onContextMenu={(event) => {
        event.preventDefault();
        event.currentTarget.querySelector<HTMLElement>(":scope > .lab-inline-button")!.click();
      }}
    >
      <button
        type="button"
        className="mcx-projects-entry"
        style={{ paddingLeft: `calc(var(--row-pad) + ${depth * 19}px)` }}
        aria-expanded={isFolder ? open : undefined}
        aria-current={current || undefined}
        onClick={onPress}
      >
        <span className="mcx-projects-icon">
          {isFolder ? <ZedFolderIcon path={entry.name} open={open} /> : <ZedFileIcon path={entry.name} />}
        </span>
        <span className="mcx-projects-name">{entry.name}</span>
        <span className="mcx-projects-facts">
          {downloaded && <span role="status">Downloaded</span>}
          {archived && <span>Archived</span>}
          {version && <span className="mcx-projects-version-number">v{version.number}</span>}
          {version && <span className="mcx-projects-size">{version.bytes.toLocaleString("en-US")} bytes</span>}
        </span>
      </button>
      <Menu label={`Actions for ${entry.name}`} entries={entriesOfMenu}>
        {(opener) => <InlineIconButton icon="more-horizontal" label={`Actions for ${entry.name}`} {...opener} />}
      </Menu>
    </div>
  );
}
