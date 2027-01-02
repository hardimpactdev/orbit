// An open document: where it is and what can be done with it in the bar, then its text, its versions and its details.
import { useEffect, useRef, useState } from "react";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import {
  Button,
  Card,
  Cards,
  Copy,
  DetailNotice,
  EmptyState,
  Icon,
  Loading,
  PanelBar,
  PanelBarButton,
  PanelBarGroup,
  PanelBarSpacer,
  PanelBarTabs,
  PanelBarText,
  Property,
  PropertyList,
  TextBox,
  useConfirm,
} from "../shared";
import { MoreRows } from "./Dependencies";
import {
  attempt,
  bodyOf,
  isArchived,
  isText,
  refusal,
  trailOf,
  type DocumentEntry,
  type DocumentVersion,
  type Documents,
} from "./documentStore";
import { useFixture } from "./useFixture";

type View = "content" | "versions" | "details";
const STATES = ["ready", "loading", "error", "conflict", "body unavailable", "versions loading", "versions failed"] as const;
const PAGE = 10;
/** What is coloured while it is written, as in API. */
const LANGUAGES: Readonly<Record<string, string>> = { "application/json": "json", "application/yaml": "yaml" };
const CONFLICT = { lead: "Not saved.", text: refusal("revision_conflict"), conflict: true };
const bytes = (count: number) => `${count.toLocaleString("en-US")} bytes`;
const author = (version: DocumentVersion | undefined) => version?.node ?? "Deleted / unknown Node";

export function Document({
  entry,
  documents,
  treeShown,
  onTree,
  onFolder,
  onClose,
  onDraft,
}: {
  entry: DocumentEntry;
  documents: Documents;
  treeShown: boolean;
  onTree: () => void;
  /** Shows a folder of its path in the tree. */
  onFolder: (id: string) => void;
  onClose: () => void;
  onDraft: (draft: boolean) => void;
}) {
  const [state, setState] = useFixture("documentState", "Document", STATES);
  const current = entry.versions[0];
  const editable = isText(entry) && state !== "body unavailable";
  const saved = current?.text ?? "";
  const [view, setView] = useState<View>("content");
  const [draft, setDraft] = useState(state === "conflict" && editable ? `${saved}\nA line that is not saved yet.\n` : saved);
  const [preview, setPreview] = useState(false);
  const [busy, setBusy] = useState("");
  const [said, setSaid] = useState("");
  const [problem, setProblem] = useState<{ lead: string; text: string; conflict?: boolean }>();
  const file = useRef<HTMLInputElement>(null);
  const confirm = useConfirm();
  const archived = isArchived(documents.entries, entry);
  const dirty = editable && draft !== saved;
  const waits = !!busy || state === "loading";

  // The page asks before it leaves a draft behind
  useEffect(() => {
    onDraft(dirty);
    return () => onDraft(false);
  }, [dirty]);
  // Opened, or put into it by the inspector
  useEffect(() => {
    if (state === "conflict") setProblem(CONFLICT);
    else if (state === "error") setProblem({ lead: "Not reloaded.", text: refusal("storage_unavailable") });
    else if (state === "body unavailable") setProblem({ lead: "No content.", text: refusal("body_unavailable") });
    else setProblem(undefined);
  }, [state]);

  /** Works for a moment, then does it or says why not. */
  const work = (name: string, action: () => void) => {
    setBusy(name);
    setTimeout(() => {
      setBusy("");
      const refused = attempt(action);
      setProblem(refused ? { lead: "Not done.", text: refused } : undefined);
    }, 500);
  };
  const done = (what: string) => {
    setSaid(what);
    setTimeout(() => setSaid((now) => (now === what ? "" : now)), 1800);
  };
  const save = () => {
    if (!dirty || waits || archived) return;
    if (state === "conflict") return setProblem(CONFLICT);
    work("save", () => documents.save(entry.id, draft));
  };
  const reload = () => {
    const run = () =>
      work("reload", () => {
        setDraft(saved);
        if (state !== "ready") setState("ready");
      });
    if (!dirty) return run();
    confirm.ask({
      title: "Reload and discard the unsaved draft?",
      body: "Copy it first to keep it.",
      confirm: "Reload",
      destructive: true,
      run,
    });
  };
  const copyDraft = async () => {
    if (await copyFeedText(draft)) done("copy");
  };
  const replace = async (chosen: File) => {
    const body = await bodyOf(chosen);
    const run = () =>
      work("upload", () => {
        documents.replace(entry.id, body);
        setDraft(body.text ?? "");
      });
    if (!dirty) return run();
    confirm.ask({
      title: "Replace content and discard the unsaved draft?",
      body: "Uploading a replacement file will discard your unsaved draft.",
      confirm: "Replace",
      run,
    });
  };
  const restore = (version: DocumentVersion) =>
    confirm.ask({
      title: `Restore v${version.number} as a new version?`,
      body: dirty
        ? "Discard the draft and restore this version?"
        : "This publishes the selected version’s bytes as a new version.",
      confirm: "Restore",
      run: () =>
        work("restore", () => {
          documents.restoreVersion(entry.id, version);
          setDraft(version.text ?? "");
        }),
    });

  const folders = trailOf(documents.entries, entry).slice(0, -1);
  return (
    <section
      className="mcx-projects-doc"
      aria-label={entry.name}
      onKeyDown={(event) => {
        if (!(event.metaKey || event.ctrlKey) || event.key.toLowerCase() !== "s") return;
        event.preventDefault();
        save();
      }}
    >
      <PanelBar label="Document toolbar">
        <PanelBarGroup className="mcx-projects-path">
          <PanelBarButton icon="arrow-left" label="Back to Documents" onClick={onClose} />
          <nav aria-label="Document folders">
            <button type="button" onClick={onClose}>
              Documents
            </button>
            {folders.map((folder) => (
              <button key={folder.id} type="button" onClick={() => onFolder(folder.id)}>
                <Icon name="chevron-right" />
                <span>{folder.name}</span>
              </button>
            ))}
            <span aria-current="page">
              <Icon name="chevron-right" />
              <b>{entry.name}</b>
            </span>
          </nav>
          {archived ? (
            <PanelBarText className="mcx-projects-stand" data-keep="">Archived, read only</PanelBarText>
          ) : (
            editable && (
              <PanelBarText className="mcx-projects-stand" role="status">
                {busy === "save" ? "Saving…" : dirty ? "Unsaved draft" : "Saved"}
              </PanelBarText>
            )
          )}
        </PanelBarGroup>
        <PanelBarGroup>
          <PanelBarButton
            icon="refresh"
            label={busy === "reload" ? "Reloading…" : "Reload metadata and content"}
            aria-busy={busy === "reload" || undefined}
            disabled={waits}
            onClick={reload}
          />
          <PanelBarButton
            icon={said === "download" ? "check" : "download"}
            label={said === "download" ? "Downloaded" : "Download current"}
            disabled={waits}
            onClick={() => done("download")}
          />
          {!archived && (
            <PanelBarButton
              icon="upload"
              label={busy === "upload" ? "Uploading…" : "Upload replacement (new version, up to 10 MiB)"}
              disabled={waits}
              onClick={() => file.current!.click()}
            />
          )}
          <PanelBarButton
            icon="file-tree"
            label={treeShown ? "Hide documents" : "Show documents"}
            className="mcx-projects-tree-switch"
            aria-pressed={treeShown}
            onClick={onTree}
          />
        </PanelBarGroup>
        {editable && (
          <PanelBarButton primary label="Save" data-tip="Save (⌘S)" disabled={!dirty || waits || archived} onClick={save}>
            Save
          </PanelBarButton>
        )}
        <input
          ref={file}
          type="file"
          hidden
          aria-label="Replacement"
          onChange={(event) => {
            const chosen = event.target.files?.[0];
            event.target.value = "";
            if (chosen) void replace(chosen);
          }}
        />
      </PanelBar>
      <PanelBar line label="Document view toolbar" className="mcx-projects-views">
        <PanelBarTabs<View>
          underline
          label="Document view"
          active={view}
          onPick={setView}
          tabs={[
            { id: "content", name: "Content" },
            { id: "versions", name: "Version history", count: entry.versions.length },
            { id: "details", name: "Details" },
          ]}
        />
        {view === "content" && editable && state !== "loading" && (
          <>
            <PanelBarSpacer />
            <PanelBarGroup>
              <PanelBarButton
                icon={preview ? "edit" : "show"}
                label={preview ? "Edit text" : "Safe preview"}
                onClick={() => setPreview(!preview)}
              />
              <PanelBarButton
                icon={said === "copy" ? "check" : "copy"}
                label={said === "copy" ? "Draft copied" : "Copy draft"}
                onClick={() => void copyDraft()}
              />
            </PanelBarGroup>
          </>
        )}
      </PanelBar>
      {problem && (
        <div className="mcx-projects-problem" role="alert">
          <DetailNotice tone={problem.conflict ? "question" : "error"} lead={problem.lead}>
            {problem.text}
          </DetailNotice>
          {problem.conflict && (
            <div>
              <Button icon="copy" onClick={() => void copyDraft()}>
                {said === "copy" ? "Draft copied" : "Copy draft"}
              </Button>
              <Button icon="refresh" onClick={reload}>
                Reload
              </Button>
            </div>
          )}
        </div>
      )}
      {state === "loading" ? (
        <Loading />
      ) : view === "content" ? (
        editable ? (
          <div className="mcx-projects-text data-syntax">
            {preview ? (
              <pre className="panel-bar-scroller" tabIndex={0} aria-label="Safe preview">
                {draft}
              </pre>
            ) : (
              <TextBox
                aria-label="Document content"
                {...(LANGUAGES[current!.mediaType] && { language: LANGUAGES[current!.mediaType] })}
                value={draft}
                readOnly={waits || archived}
                onChange={(event) => setDraft(event.target.value)}
              />
            )}
            <p className="mcx-projects-hint">
              Preview is escaped text, including Markdown and JSON. No markup or scripts run. Save is explicit.
            </p>
          </div>
        ) : (
          <EmptyState icon="file" title="No text to edit">
            Attachment, oversized text, or unavailable body: use download and upload replacement.
          </EmptyState>
        )
      ) : view === "versions" ? (
        <Versions
          versions={entry.versions}
          state={state === "versions loading" ? "loading" : state === "versions failed" ? "failed" : "ready"}
          onReady={() => setState("ready")}
          busy={waits}
          canRestore={!archived}
          onRestore={restore}
        />
      ) : (
        <div className="mcx-projects-details">
          <PropertyList>
            <Property icon="file-text" label="Type">
              {current?.mediaType ?? "—"}
            </Property>
            <Property icon="chart" label="Size">
              {current ? bytes(current.bytes) : "—"}
            </Property>
            <Property icon="layers" label="Version">
              {current?.number ?? "—"} · revision {entry.revision}
            </Property>
            <Property icon="server" label="Author">
              {author(current)}
            </Property>
            <Property icon="add" label="Created">
              {entry.createdAt}
            </Property>
            <Property icon="clock" label="Updated">
              {entry.updatedAt}
            </Property>
            <Property icon="lock" label="SHA-256">
              <span className="mc-cut mcx-projects-hash" data-tip={current?.sha256}>
                {current?.sha256 ?? "—"}
              </span>
              {current && <Copy value={current.sha256} label="Copy SHA-256" />}
            </Property>
          </PropertyList>
        </div>
      )}
      {confirm.view}
    </section>
  );
}

function Versions({
  versions,
  state,
  onReady,
  busy,
  canRestore,
  onRestore,
}: {
  versions: readonly DocumentVersion[];
  state: "ready" | "loading" | "failed";
  onReady: () => void;
  busy: boolean;
  canRestore: boolean;
  onRestore: (version: DocumentVersion) => void;
}) {
  const [pages, setPages] = useState(1);
  const [downloaded, setDownloaded] = useState("");
  if (state === "loading") return <Loading />;
  if (state === "failed")
    return (
      <p className="mcx-projects-say" role="alert">
        <span>{refusal("storage_unavailable")}</span>
        <button type="button" className="mc-property-link" onClick={onReady}>
          Try again
        </button>
      </p>
    );
  const shown = versions.slice(0, pages * PAGE);
  return (
    <div className="mcx-projects-versions">
      <Cards>
        <Card label="Version history">
          <ul>
            {shown.map((version) => (
              <li key={version.id}>
                <div>
                  <b>v{version.number}</b>
                  <small>
                    {version.createdAt} · {author(version)} · {bytes(version.bytes)} · {version.mediaType}
                  </small>
                </div>
                <code data-tip={`SHA-256: ${version.sha256}`}>{version.sha256.slice(0, 12)}</code>
                <PanelBarGroup>
                  <PanelBarButton
                    icon={downloaded === version.id ? "check" : "download"}
                    label={downloaded === version.id ? "Downloaded" : `Download v${version.number}`}
                    disabled={busy}
                    onClick={() => {
                      setDownloaded(version.id);
                      setTimeout(() => setDownloaded((id) => (id === version.id ? "" : id)), 1800);
                    }}
                  />
                  <PanelBarButton
                    icon="undo"
                    label={`Restore v${version.number}`}
                    disabled={busy || !canRestore}
                    onClick={() => onRestore(version)}
                  />
                </PanelBarGroup>
              </li>
            ))}
          </ul>
        </Card>
      </Cards>
      {shown.length < versions.length && <MoreRows fails={false} shown={pages} onMore={() => setPages(pages + 1)} />}
    </div>
  );
}
