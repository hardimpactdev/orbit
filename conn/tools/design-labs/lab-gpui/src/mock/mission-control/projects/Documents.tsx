// A project's documents: the tree over the whole page, or beside the document that is open. Narrow, one of the two.
import { useState } from "react";
import { EmptyState, Loading, PanelBar, PanelBarButton, PanelBarGroup, useConfirm } from "../shared";
import { Document } from "./Document";
import { DocumentDialog, type DocumentAction } from "./DocumentDialogs";
import { DocumentTree, TREE_STATES } from "./DocumentTree";
import { find, trailOf, useDocuments } from "./documentStore";
import type { ProjectRecord } from "./fixture";
import { useFixture } from "./useFixture";
import "./documents.css";

interface Props {
  project: ProjectRecord;
  /** Whether the Hub has documents at all. */
  extension: "on" | "loading" | "off";
  /** The open document's id, or an empty string. */
  open: string;
  onOpen: (id: string) => void;
  onDraft: (draft: boolean) => void;
}

export function Documents(props: Props) {
  if (props.extension === "loading") return <Loading label="Loading Hub extension state…" />;
  if (props.extension === "off")
    return (
      <EmptyState icon="file-text" title="Documents are off">
        The documents extension is disabled on this Hub.
      </EmptyState>
    );
  return <Workspace {...props} />;
}

function Workspace({ project, open, onOpen, onDraft }: Props) {
  const [state, setState] = useFixture("documentsState", "Documents", TREE_STATES);
  const documents = useDocuments(project, state === "empty");
  const { entries } = documents;
  const entry = find(entries, open);
  const above = (id: string) => trailOf(entries, find(entries, id)).slice(0, -1).map((folder) => folder.id);
  // The first folder is open at first, so that the page shows what a folder looks like
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => {
    const first = entries.find((item) => item.kind === "folder" && !item.parent && !item.archived);
    return new Set([...(first ? [first.id] : []), ...above(open)]);
  });
  // Where a new entry goes at first: the folder that was used last
  const [folder, setFolder] = useState<string | null>(entry?.parent ?? null);
  const [action, setAction] = useState<DocumentAction>();
  const [treeShown, setTreeShown] = useState(true);
  const [draft, setDraft] = useState(false);
  const confirm = useConfirm();

  const leave = (body: string, run: () => void) => {
    if (!draft) return run();
    confirm.ask({
      title: "Discard the unsaved draft?",
      body: `You have unsaved changes in this document. ${body}`,
      confirm: "Discard draft",
      destructive: true,
      run,
    });
  };
  const show = (id: string) => {
    if (id === open) return;
    leave("Opening another one will discard them.", () => {
      setFolder(find(entries, id)?.parent ?? null);
      onOpen(id);
    });
  };
  const close = (run = () => {}) =>
    leave("Returning to the document list will discard them.", () => {
      run();
      onOpen("");
    });
  const expand = (ids: readonly string[]) => setExpanded(new Set([...expanded, ...ids]));

  return (
    <div className="mcx-projects-docs" data-open={!!open || undefined} data-tree={treeShown || undefined}>
      {open &&
        (entry?.kind === "file" ? (
          <Document
            key={entry.id}
            entry={entry}
            documents={documents}
            treeShown={treeShown}
            onTree={() => setTreeShown(!treeShown)}
            onFolder={(id) =>
              close(() => {
                expand([...above(id), id]);
                setFolder(id);
              })
            }
            onClose={() => close()}
            onDraft={(next) => {
              setDraft(next);
              onDraft(next);
            }}
          />
        ) : (
          <section className="mcx-projects-doc" aria-label="Document">
            <PanelBar label="Document toolbar">
              <PanelBarGroup>
                <PanelBarButton icon="arrow-left" label="Back to Documents" onClick={() => onOpen("")} />
              </PanelBarGroup>
            </PanelBar>
            <EmptyState icon="file" title="No such document">
              It was removed, or the link is not complete.
            </EmptyState>
          </section>
        ))}
      <DocumentTree
        entries={entries}
        state={state}
        onReady={() => setState("ready")}
        current={open}
        expanded={expanded}
        onExpand={(id, opens) => {
          const next = new Set(expanded);
          if (opens) next.add(id);
          else next.delete(id);
          setExpanded(next);
          setFolder(opens ? id : (find(entries, id)?.parent ?? null));
        }}
        onOpen={show}
        onAct={setAction}
      />
      {action && (
        <DocumentDialog
          action={action}
          documents={documents}
          folder={folder}
          onClose={() => setAction(undefined)}
          onDone={(into) => {
            setAction(undefined);
            if (state === "empty") setState("ready");
            if (into !== undefined) {
              setFolder(into);
              if (into) expand([...above(into), into]);
            }
            if (action.kind === "remove" && open && trailOf(entries, entry).some((step) => step.id === action.id)) onOpen("");
          }}
        />
      )}
      {confirm.view}
    </div>
  );
}
