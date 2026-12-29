// The Diff panel (`?panel=diff`), from GPUI `conn-panel-diff/src/lib.rs`: its controls in their order,
// labels and states, in the lab's shared bar. The change is invented (`diffFixture.ts`). Its review of
// a pull request's file (threads, drafts, verdict) is not here.
import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import HighlightedCode from "../../../lab-ios/src/components/HighlightedCode";
import { ALL, BASE, COMMITS, HEAD, REFS, TURNS, UNCOMMITTED, withoutWhitespace } from "./diffFixture";
import type { DiffFile, DiffHunk, DiffLine } from "./diffFixture";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";
import { Menu, type MenuEntry } from "./Menu";
import { PanelBar, PanelBarButton, PanelBarDivider, PanelBarGroup, PanelBarSpacer, PanelBarText } from "./PanelBar";
import { ZedFileIcon } from "./ZedIcon";
import "./DiffPanel.css";

const LIST_WIDTH = 216;
const LIST_MIN = 140;
const LIST_MAX = 420;

/** `branch`, `working-tree`, `commit:<sha>`, `all` or `turn:<number>`. */
type Scope = string;
const isGit = (scope: Scope) => scope !== "all" && !scope.startsWith("turn:");
const commitOf = (scope: Scope) => COMMITS.find((commit) => scope === "commit:" + commit.sha);
function scopeLabel(scope: Scope) {
  if (scope === "branch") return "Changes";
  if (scope === "working-tree") return "Uncommitted";
  if (scope === "all") return "All turns";
  return commitOf(scope)?.subject.slice(0, 28) ?? "Turn " + scope.slice(5);
}
function scopeFiles(scope: Scope): readonly DiffFile[] {
  if (scope === "working-tree") return UNCOMMITTED;
  if (scope.startsWith("turn:")) return TURNS[Number(scope.slice(5)) - 1] ?? [];
  return commitOf(scope)?.files ?? ALL;
}

const language = (path: string) =>
  path.endsWith(".blade.php") ? "xml" : path.endsWith(".php") ? "php" : path.endsWith(".md") ? "markdown" : "";
const change = { "+": "added", "-": "removed", " ": undefined } as const;

/** Removed lines beside the added ones that replace them. */
function pairs(lines: readonly DiffLine[]) {
  const rows: [DiffLine | undefined, DiffLine | undefined][] = [];
  for (let at = 0; at < lines.length; ) {
    if (lines[at]!.kind === " ") {
      rows.push([lines[at], lines[at]]);
      at += 1;
      continue;
    }
    const removed: DiffLine[] = [];
    const added: DiffLine[] = [];
    while (lines[at]?.kind === "-") removed.push(lines[at++]!);
    while (lines[at]?.kind === "+") added.push(lines[at++]!);
    for (let i = 0; i < Math.max(removed.length, added.length); i++) rows.push([removed[i], added[i]]);
  }
  return rows;
}

function Side({ line, side, path }: { line: DiffLine | undefined; side: "old" | "new"; path: string }) {
  return (
    <span className="diff-side" data-change={line && change[line.kind]}>
      <span className="diff-gutter">{line?.[side]}</span>
      <i>{line?.kind}</i>
      <code>{line && <HighlightedCode language={language(path)} code={line.text} />}</code>
    </span>
  );
}

const Hunk = memo(function Hunk({ hunk, path, split }: { hunk: DiffHunk; path: string; split: boolean }) {
  return (
    <>
      <div className="diff-hunk">{hunk.header}</div>
      {split
        ? pairs(hunk.lines).map(([left, right], index) => (
            <div className="diff-line" data-split key={index}>
              <Side line={left} side="old" path={path} />
              <Side line={right} side="new" path={path} />
            </div>
          ))
        : hunk.lines.map((line, index) => (
            <div className="diff-line" data-change={change[line.kind]} key={index}>
              <span className="diff-gutter">{line.old}</span>
              <span className="diff-gutter">{line.new}</span>
              <i>{line.kind}</i>
              <code>
                <HighlightedCode language={language(path)} code={line.text} />
              </code>
            </div>
          ))}
    </>
  );
});

/** `+12 -3`; a zero is left out. */
const Counts = ({ added, removed }: { added: number; removed: number }) => (
  <span className="diff-counts">
    {added > 0 && <span data-change="added">+{added}</span>}
    {removed > 0 && <span data-change="removed">-{removed}</span>}
  </span>
);

const contents = ["files", "no changes", "loading", "error", "no thread"] as const;
const scopeSources = ["git and turns", "git", "turns", "none"] as const;

export function DiffPanel() {
  const content = useLabChoice("Diff", "content", "Content", contents);
  const sources = useLabChoice("Diff", "scopes", "Scopes", scopeSources);
  const hasGit = sources.startsWith("git");
  const hasTurns = sources.endsWith("turns");
  const [picked, setPicked] = useState<Scope>("branch");
  // Without a repository or without turns, the thread falls back to what it has.
  const scope = isGit(picked) ? (hasGit ? picked : "all") : hasTurns ? picked : hasGit ? "branch" : "all";
  const [base, setBase] = useState<string | null>(null);
  const [ignoring, setIgnoring] = useState(false);
  const [split, setSplit] = useState(false);
  const [wrap, setWrap] = useState(false);
  const [listed, setListed] = useState(true);
  const [width, setWidth] = useState(LIST_WIDTH);
  const [selected, setSelected] = useState(0);
  const [viewed, setViewed] = useState<ReadonlySet<string>>(new Set());
  const [reading, setReading] = useState(false);
  const body = useRef<HTMLDivElement>(null);
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);

  const files = useMemo(() => {
    if (content !== "files" || sources === "none") return [];
    const all = scopeFiles(scope);
    return ignoring ? withoutWhitespace(all) : all;
  }, [content, sources, scope, ignoring]);
  const loading = reading || content === "loading";
  const shown = !loading && (content === "files" || content === "no changes");
  const total = (key: "added" | "removed") => (shown ? files.reduce((sum, file) => sum + file[key], 0) : 0);

  /** Reads the diff again; a refresh of the same scope keeps the reader on the same file. */
  function reload(keep = true) {
    if (!keep) setSelected(0);
    setReading(true);
    clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setReading(false), 300);
  }
  function pick(next: Scope) {
    if (next === scope) return;
    setPicked(next);
    reload(false);
  }
  const sections = () => [...(body.current?.querySelectorAll<HTMLElement>(":scope > section") ?? [])];
  function scrollTo(file: number) {
    const section = sections()[file];
    if (section) body.current!.scrollTop = section.offsetTop;
  }
  // Another layout, or the same files read again: back to the file at the top
  useLayoutEffect(() => scrollTo(selected), [split, loading]);
  /** The list follows the file at the top; at the end, a chosen file that cannot get there stays chosen. */
  function follow() {
    const view = body.current!;
    let top = 0;
    sections().forEach((section, index) => {
      if (section.offsetTop <= view.scrollTop + 0.5) top = index;
    });
    const atEnd = view.scrollTop + view.clientHeight >= view.scrollHeight - 1;
    setSelected((now) => (atEnd && now >= top && now < files.length ? now : top));
  }
  function resize(event: React.PointerEvent<HTMLElement>) {
    event.preventDefault();
    const handle = event.currentTarget;
    handle.setPointerCapture(event.pointerId);
    const from = event.clientX;
    const move = (at: PointerEvent) => setWidth(Math.min(LIST_MAX, Math.max(LIST_MIN, width + at.clientX - from)));
    handle.addEventListener("pointermove", move);
    handle.addEventListener("lostpointercapture", () => handle.removeEventListener("pointermove", move), { once: true });
  }

  const choice = (label: string, value: Scope, more: { icon?: string; hint?: string } = {}): MenuEntry => ({
    label,
    checked: scope === value,
    run: () => pick(value),
    ...more,
  });
  const scopes: MenuEntry[] = [
    ...(hasGit
      ? [
          choice("Changes (branch)", "branch", { icon: "branch" }),
          choice("Uncommitted", "working-tree", { icon: "git-controls" }),
          "separator" as const,
          { heading: "Commits" },
          ...COMMITS.map((commit) => choice(commit.subject, "commit:" + commit.sha, { icon: "commit", hint: commit.sha })),
        ]
      : []),
    ...(hasGit && hasTurns ? ["separator" as const, { heading: "Thread turns" }] : []),
    ...(hasTurns
      ? [choice("All turns", "all"), ...TURNS.map((_, index) => choice(`Turn ${index + 1}`, `turn:${index + 1}`))]
      : []),
  ];

  const message = loading
    ? "Loading diff…"
    : content === "no thread"
      ? "Select a thread to view its diff."
      : content === "error"
        ? "Could not load diff: Not connected to server."
        : files.length
          ? undefined
          : "No changes in this thread.";
  return (
    <div className="lab-diff">
      <PanelBar line label="Diff toolbar">
        <PanelBarGroup className="diff-source">
          {scopes.length ? (
            <Menu label="Diff scope" align="start" entries={scopes}>
              {(opener) => (
                <PanelBarButton className="diff-scope" label={`Diff scope: ${scopeLabel(scope)}`} caret {...opener}>
                  {scopeLabel(scope)}
                </PanelBarButton>
              )}
            </Menu>
          ) : (
            <PanelBarText className="diff-scope">{scopeLabel(scope)}</PanelBarText>
          )}
          {hasGit && scope === "branch" && <PanelBarDivider />}
          {hasGit && scope === "branch" && (
            <Menu
              label="Base branch"
              align="start"
              entries={[
                { label: "Automatic", checked: base === null, run: () => base !== null && (setBase(null), reload(false)) },
                ...REFS.map((ref) => ({
                  label: ref,
                  checked: base === ref,
                  run: () => base !== ref && (setBase(ref), reload(false)),
                })),
              ]}
            >
              {(opener) => (
                <PanelBarButton className="diff-base" label={`Compare base ${base ?? BASE} to ${HEAD}`} {...opener}>
                  <span>{base ?? BASE}</span>
                  <Icon name="arrow-right" />
                  <b>{HEAD}</b>
                </PanelBarButton>
              )}
            </Menu>
          )}
        </PanelBarGroup>
        {shown && files.length > 0 && (
          <PanelBarText className="diff-total">{files.length === 1 ? "1 file" : `${files.length} files`}</PanelBarText>
        )}
        {total("added") + total("removed") > 0 && (
          <PanelBarText className="diff-sum">
            <Counts added={total("added")} removed={total("removed")} />
          </PanelBarText>
        )}
        <PanelBarSpacer />
        <PanelBarGroup>
          <PanelBarButton icon="refresh" label="Refresh diff" onClick={() => reload()} />
          <PanelBarButton
            icon="whitespace"
            label={ignoring ? "Show whitespace changes" : "Ignore whitespace"}
            aria-pressed={ignoring}
            onClick={() => {
              setIgnoring(!ignoring);
              reload();
            }}
          />
          <PanelBarButton
            icon={split ? "diff-unified" : "diff-split"}
            label={split ? "Unified diff" : "Split diff"}
            aria-pressed={split}
            onClick={() => setSplit(!split)}
          />
          <PanelBarButton icon="wrap-lines" label="Wrap lines" aria-pressed={wrap} onClick={() => setWrap(!wrap)} />
          <PanelBarButton icon="file-tree" label="Toggle file tree" aria-pressed={listed} onClick={() => setListed(!listed)} />
        </PanelBarGroup>
      </PanelBar>
      {message ? (
        <div className="diff-message" role="status">
          {message}
        </div>
      ) : (
        <div className="diff-content">
          {listed && (
            <nav className="diff-files" aria-label="Changed files" style={{ width }}>
              {files.map((file, index) => (
                <button
                  key={file.path}
                  type="button"
                  aria-current={index === selected || undefined}
                  onClick={() => {
                    setSelected(index);
                    scrollTo(index);
                  }}
                >
                  <ZedFileIcon path={file.path} />
                  <span>{file.path}</span>
                  <Counts added={file.added} removed={file.removed} />
                </button>
              ))}
            </nav>
          )}
          {listed && (
            <div className="diff-divider">
              <i title="Resize diff panes" onPointerDown={resize} onDoubleClick={() => setWidth(LIST_WIDTH)} />
            </div>
          )}
          <div ref={body} className="diff-body" data-wrap={wrap || undefined} onScroll={follow}>
            {files.map((file) => {
              const key = scope + " " + file.path;
              const seen = viewed.has(key);
              return (
                <section key={file.path} aria-label={file.path}>
                  <div className="diff-head">
                    <ZedFileIcon path={file.path} />
                    <strong>{file.path}</strong>
                    <Counts added={file.added} removed={file.removed} />
                    <button
                      type="button"
                      role="checkbox"
                      aria-checked={seen}
                      aria-label={`Mark ${file.path} as ${seen ? "unviewed" : "viewed"}`}
                      onClick={() => {
                        const next = new Set(viewed);
                        if (!next.delete(key)) next.add(key);
                        setViewed(next);
                      }}
                    >
                      {seen && <Icon name="check" />}
                    </button>
                  </div>
                  {file.hunks.length ? (
                    file.hunks.map((hunk) => <Hunk key={hunk.header} hunk={hunk} path={file.path} split={split} />)
                  ) : (
                    <div className="diff-note">{file.binary ? "Binary file changed." : "No textual diff lines."}</div>
                  )}
                </section>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}
