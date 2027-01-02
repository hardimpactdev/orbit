// What asks before it is done to a document: making, naming, moving, archiving, restoring and removing one.
import { useRef, useState } from "react";
import { Button, Checkbox, Dialog, Field, Select, TextBox, TextLine, useConfirm } from "../shared";
import { attempt, bodyOf, find, isArchived, pathOf, type Body, type Documents } from "./documentStore";

export type DocumentAction =
  | { readonly kind: "create-folder" | "create-text" | "upload" }
  | { readonly kind: "rename" | "move" | "archive" | "restore" | "remove"; readonly id: string };

const ROOT = "Root";
const TYPES: Readonly<Record<string, string>> = {
  Markdown: "text/markdown",
  "Plain text": "text/plain",
  JSON: "application/json",
};
/** As long as the Hub takes in the lab. */
const answer = (run: () => void) => setTimeout(run, 450);

interface Props {
  documents: Documents;
  /** The folder a new entry goes into at first. */
  folder: string | null;
  onClose: () => void;
  /** It is done. With the folder that something is in now, so that it can be shown. */
  onDone: (folder?: string | null) => void;
}

export function DocumentDialog({ action, ...props }: Props & { action: DocumentAction }) {
  if (!("id" in action)) return <NewEntry {...props} kind={action.kind} />;
  if (action.kind === "rename" || action.kind === "move") return <Place {...props} kind={action.kind} id={action.id} />;
  return <Sure {...props} kind={action.kind} id={action.id} />;
}

/** The folders something can go into, by their paths. */
function useFolders({ entries }: Documents, except?: string) {
  const ids = new Map<string, string | null>([[ROOT, null]]);
  const paths = entries
    .filter((entry) => entry.kind === "folder" && entry.id !== except && !isArchived(entries, entry))
    .map((entry) => [pathOf(entries, entry.id), entry.id] as const)
    .sort(([a], [b]) => a.localeCompare(b));
  for (const [path, id] of paths) ids.set(path, id);
  return { options: [...ids.keys()], idOf: (path: string) => ids.get(path) ?? null };
}
const Revision = ({ of }: { of: number }) => (
  <p className="mcx-projects-hint">Revision {of}. No automatic conflict retry.</p>
);

function NewEntry({ kind, documents, folder, onClose, onDone }: Props & { kind: "create-folder" | "create-text" | "upload" }) {
  const folders = useFolders(documents);
  const start = pathOf(documents.entries, folder);
  const [parent, setParent] = useState(folders.options.includes(start) ? start : ROOT);
  const [name, setName] = useState("");
  const [type, setType] = useState("Markdown");
  const [text, setText] = useState("");
  const [file, setFile] = useState<{ name: string; body: Body }>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const input = useRef<HTMLInputElement>(null);
  const confirm = useConfirm();
  const title = kind === "create-folder" ? "Create folder" : kind === "create-text" ? "New text file" : "Upload file";
  const close = () => {
    if (!text && !file) return onClose();
    confirm.ask({
      title: "Discard the unsaved new file?",
      body: "Closing this dialog will discard your unsaved file.",
      confirm: "Discard",
      destructive: true,
      run: onClose,
    });
  };
  const submit = () => {
    setBusy(true);
    setError(undefined);
    answer(() => {
      setBusy(false);
      const body = kind === "upload" ? file?.body : kind === "create-text" ? { mediaType: TYPES[type]!, text } : undefined;
      const refused = attempt(() => documents.create(folders.idOf(parent), name.trim(), body));
      if (refused) setError(refused);
      else onDone(folders.idOf(parent));
    });
  };
  return (
    <>
      <Dialog
        title={title}
        confirm={kind === "upload" ? "Upload" : "Create"}
        wide={kind === "create-text"}
        disabled={!name.trim() || (kind === "upload" && !file)}
        busy={busy}
        error={error}
        onSubmit={submit}
        onClose={close}
      >
        {kind === "upload" && (
          <Field label="File (up to 10 MiB)">
            <span className="mcx-projects-file">
              <Button icon="upload" disabled={busy} onClick={() => input.current!.click()}>
                {file ? "Choose another" : "Choose file"}
              </Button>
              <span data-empty={!file || undefined}>
                {file ? `${file.name} · ${(file.body.bytes ?? 0).toLocaleString("en-US")} bytes` : "No file chosen"}
              </span>
              <input
                ref={input}
                type="file"
                hidden
                aria-label="File"
                onChange={async (event) => {
                  const chosen = event.target.files?.[0];
                  event.target.value = "";
                  if (!chosen) return;
                  setFile({ name: chosen.name, body: await bodyOf(chosen) });
                  setError(undefined);
                  if (!name.trim()) setName(chosen.name);
                }}
              />
            </span>
          </Field>
        )}
        <Field label="Name">
          <TextLine
            aria-label="Name"
            autoFocus
            required
            value={name}
            onChange={(event) => {
              setName(event.target.value);
              setError(undefined);
            }}
          />
        </Field>
        <Field label="Folder">
          <Select label="Folder" value={parent} options={folders.options} onChange={setParent} />
        </Field>
        {kind === "create-text" && (
          <>
            <Field label="Type">
              <Select label="Type" value={type} options={Object.keys(TYPES)} onChange={setType} />
            </Field>
            <Field label="Content">
              <span className="mcx-projects-body data-syntax">
                <TextBox
                  aria-label="Content"
                  {...(type === "JSON" && { language: "json" })}
                  value={text}
                  onChange={(event) => setText(event.target.value)}
                />
              </span>
            </Field>
          </>
        )}
      </Dialog>
      {confirm.view}
    </>
  );
}

/** A new name, or another folder. */
function Place({ kind, id, documents, onClose, onDone }: Props & { kind: "rename" | "move"; id: string }) {
  const entry = find(documents.entries, id)!;
  const folders = useFolders(documents, id);
  const [name, setName] = useState(entry.name);
  const [parent, setParent] = useState(pathOf(documents.entries, entry.parent) || ROOT);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const renames = kind === "rename";
  return (
    <Dialog
      title={`${renames ? "Rename" : "Move"}: ${entry.name}`}
      confirm={renames ? "Rename" : "Move"}
      disabled={!name.trim()}
      busy={busy}
      error={error}
      onClose={onClose}
      onSubmit={() => {
        setBusy(true);
        answer(() => {
          setBusy(false);
          const refused = attempt(() =>
            renames ? documents.rename(id, name.trim()) : documents.move(id, folders.idOf(parent)),
          );
          if (refused) setError(refused);
          else onDone(renames ? undefined : folders.idOf(parent));
        });
      }}
    >
      {renames ? (
        <Field label="Name">
          <TextLine
            aria-label="Name"
            autoFocus
            required
            value={name}
            onChange={(event) => {
              setName(event.target.value);
              setError(undefined);
            }}
          />
        </Field>
      ) : (
        <Field label="Destination">
          <Select
            label="Destination"
            value={parent}
            options={folders.options}
            onChange={(path) => {
              setParent(path);
              setError(undefined);
            }}
          />
        </Field>
      )}
      <Revision of={entry.revision} />
    </Dialog>
  );
}

function Sure({ kind, id, documents, onClose, onDone }: Props & { kind: "archive" | "restore" | "remove"; id: string }) {
  const entry = find(documents.entries, id)!;
  const [recursive, setRecursive] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const removes = kind === "remove";
  const verb = removes ? "Remove permanently" : kind === "archive" ? "Archive" : "Restore";
  return (
    <Dialog
      title={`${verb}: ${entry.name}`}
      confirm={verb}
      destructive={removes}
      busy={busy}
      error={error}
      onClose={onClose}
      onSubmit={() => {
        setBusy(true);
        answer(() => {
          setBusy(false);
          const refused = attempt(() => (removes ? documents.remove(id, recursive) : documents[kind](id)));
          if (refused) setError(refused);
          else onDone();
        });
      }}
    >
      {removes && (
        <p className="mcx-projects-words">
          Permanently remove {entry.kind} “{pathOf(documents.entries, id)}” and all its versions. This cannot be undone.
        </p>
      )}
      {removes && entry.kind === "folder" && (
        <>
          <p className="mcx-projects-hint">
            Inspect the folder’s children before confirming. Its revision is not a snapshot of descendant content.
          </p>
          <label className="mcx-projects-check">
            <Checkbox
              checked={recursive}
              onChange={(event) => {
                setRecursive(event.target.checked);
                setError(undefined);
              }}
            />
            <span>Recursively remove every descendant, including archived files and their versions</span>
          </label>
        </>
      )}
      <Revision of={entry.revision} />
    </Dialog>
  );
}
