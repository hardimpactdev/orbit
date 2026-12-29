// The documents while the page is open: where each one is, what may be done with it and what comes of it.
import { useSyncExternalStore } from "react";
import {
  bytesOf,
  documentsFor,
  mediaTypeOf,
  sumOf,
  timeOf,
  type DocumentEntry,
  type DocumentVersion,
} from "./documentsFixture";

export type { DocumentEntry, DocumentVersion } from "./documentsFixture";
type Entries = readonly DocumentEntry[];
interface Project {
  readonly id: string;
  readonly name: string;
}

export const MAX_UPLOAD = 10 * 1024 * 1024;
const MAX_TEXT = 1024 * 1024;
const TEXT_TYPES = ["text/plain", "text/markdown", "application/json", "application/yaml", "text/csv"];

/** Why something cannot be done: what to do about it, then the Hub's code. */
const REFUSALS = {
  revision_conflict:
    "Another writer changed this entry. Copy your draft or deliberately reload before saving again. No change was committed.",
  body_unavailable:
    "Stored bytes are missing or corrupt. Ask the operator to recover storage; metadata and history remain available.",
  storage_unavailable: "Storage is unavailable. Keep your draft and retry after storage recovers.",
  archived: "Restore the parent folders before restoring or editing this entry.",
  name_conflict: "Choose another name. Archived siblings also reserve names.",
  folder_not_empty: "Folder is not empty. Inspect descendants and confirm recursive removal.",
  invalid_parent: "Cannot move a folder into itself or one of its descendants.",
  content_too_large: "Uploads must be at most 10 MiB.",
} as const;
export type Refusal = keyof typeof REFUSALS;
export const refusal = (code: Refusal) => `${REFUSALS[code]} (project_documents.${code})`;
class Refused extends Error {}
const refuse = (code: Refusal): never => {
  throw new Refused(refusal(code));
};
/** What a refused action says, or nothing when it went well. */
export function attempt(action: () => void): string | undefined {
  try {
    action();
    return undefined;
  } catch (error) {
    if (error instanceof Refused) return error.message;
    throw error;
  }
}

export const find = (entries: Entries, id: string | null) => entries.find((entry) => entry.id === id);
/** The folders from the root to an entry, itself last. */
export function trailOf(entries: Entries, entry: DocumentEntry | undefined): DocumentEntry[] {
  return entry ? [...trailOf(entries, find(entries, entry.parent)), entry] : [];
}
export const pathOf = (entries: Entries, id: string | null) =>
  trailOf(entries, find(entries, id))
    .map((entry) => entry.name)
    .join("/");
export const isArchived = (entries: Entries, entry: DocumentEntry) =>
  trailOf(entries, entry).some((step) => step.archived);
export const isText = (entry: DocumentEntry) => {
  const current = entry.versions[0];
  return !!current && current.text !== undefined && TEXT_TYPES.includes(current.mediaType) && current.bytes <= MAX_TEXT;
};

// They outlive a visit to another tab or page, not a reload.
const all = new Map<string, Entries>();
const listeners = new Set<() => void>();
function read(project: Project) {
  if (!all.has(project.id)) all.set(project.id, documentsFor(project));
  return all.get(project.id)!;
}
function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
const NONE: Entries = [];

let made = 0;
const now = () => timeOf(new Date());
/** What a new version holds: a text, or a file's size and type. */
export interface Body {
  readonly mediaType: string;
  readonly text?: string | undefined;
  readonly bytes?: number;
}
const version = (number: number, { mediaType, text, bytes }: Body): DocumentVersion => ({
  id: `made-${++made}`,
  number,
  mediaType,
  bytes: bytes ?? bytesOf(text ?? ""),
  sha256: sumOf(text ?? `${mediaType} ${bytes} ${made}`),
  createdAt: now(),
  node: "node-2",
  ...(text !== undefined && { text }),
});

/** A project's documents and everything that can be done with them. A refused action throws; see `attempt`. */
export function useDocuments(project: Project, empty = false) {
  const stored = useSyncExternalStore(subscribe, () => read(project));
  const entries = empty ? NONE : stored;
  const put = (next: Entries) => {
    all.set(project.id, next);
    for (const listener of listeners) listener();
  };
  const change = (id: string, next: Partial<DocumentEntry>) =>
    put(
      entries.map((entry) =>
        entry.id === id ? { ...entry, ...next, revision: entry.revision + 1, updatedAt: now() } : entry,
      ),
    );
  const checkPlace = (parent: string | null, name: string, self?: string) => {
    const folder = find(entries, parent);
    if (folder && isArchived(entries, folder)) refuse("archived");
    if (entries.some((entry) => entry.id !== self && entry.parent === parent && entry.name === name)) refuse("name_conflict");
  };
  const add = (id: string, body: Body) => {
    const entry = find(entries, id)!;
    if (isArchived(entries, entry)) refuse("archived");
    change(id, { versions: [version((entry.versions[0]?.number ?? 0) + 1, body), ...entry.versions] });
  };
  return {
    entries,
    create(parent: string | null, name: string, body?: Body) {
      checkPlace(parent, name);
      if ((body?.bytes ?? 0) > MAX_UPLOAD) refuse("content_too_large");
      put([
        ...entries,
        {
          id: `new-${++made}`,
          parent,
          kind: body ? "file" : "folder",
          name,
          revision: 1,
          archived: false,
          createdAt: now(),
          updatedAt: now(),
          versions: body ? [version(1, body)] : [],
        },
      ]);
    },
    rename(id: string, name: string) {
      checkPlace(find(entries, id)!.parent, name, id);
      change(id, { name });
    },
    move(id: string, parent: string | null) {
      if (trailOf(entries, find(entries, parent)).some((step) => step.id === id)) refuse("invalid_parent");
      checkPlace(parent, find(entries, id)!.name, id);
      change(id, { parent });
    },
    archive: (id: string) => change(id, { archived: true }),
    restore(id: string) {
      const above = find(entries, find(entries, id)!.parent);
      if (above && isArchived(entries, above)) refuse("archived");
      change(id, { archived: false });
    },
    remove(id: string, recursive: boolean) {
      const below = entries.filter((entry) => trailOf(entries, entry).some((step) => step.id === id));
      if (below.length > 1 && !recursive) refuse("folder_not_empty");
      put(entries.filter((entry) => !below.includes(entry)));
    },
    save: (id: string, text: string) => add(id, { mediaType: find(entries, id)!.versions[0]!.mediaType, text }),
    replace(id: string, body: Body) {
      if ((body.bytes ?? 0) > MAX_UPLOAD) refuse("content_too_large");
      add(id, body);
    },
    restoreVersion: (id: string, { mediaType, bytes, text }: DocumentVersion) => add(id, { mediaType, bytes, text }),
  };
}
export type Documents = ReturnType<typeof useDocuments>;

/** A chosen file as a version's body. Only a text that can be edited here is read. */
export async function bodyOf(file: File): Promise<Body> {
  const mediaType = file.type || mediaTypeOf(file.name);
  const readable = TEXT_TYPES.includes(mediaType) && file.size <= MAX_TEXT;
  return { mediaType, bytes: file.size, ...(readable && { text: await file.text() }) };
}
