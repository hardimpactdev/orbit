import { type CSSProperties, Fragment, useMemo, useState } from "react";
import { Counts } from "@/components/Counts";
import { LoadingRow } from "@/components/EmptyState";
import { Icon, Tool } from "@/components/Icon";
import { ReviewThreadBody } from "@/components/ReviewThread";
import type { CodeFileEntry, DiffHunk, ParsedDiffFile } from "@/lib/diff";
import { highlightLanguage, highlightLine } from "@/lib/highlight";
import type {
  IssueReactionContent,
  PullRequestFileViewedState,
  PullRequestReviewThread,
} from "@/types";

export interface FileDiffState {
  status: "idle" | "loading" | "loaded" | "error";
  diff?: ParsedDiffFile;
  fullContentsLoaded?: boolean;
  error?: string;
}

interface CodeTabProps {
  files: CodeFileEntry[];
  loadingFiles: boolean;
  filesError: string | null;
  viewedStates: Record<string, PullRequestFileViewedState>;
  canToggleViewed: boolean;
  diffsByPath: Record<string, FileDiffState>;
  selectedPath: string | null;
  reviewThreads: PullRequestReviewThread[];
  canReply: boolean;
  canResolve: boolean;
  reactionsEnabled: boolean;
  onSelectFile: (path: string, opts?: { forceFullContents?: boolean }) => void;
  onToggleViewed: (path: string, viewed: boolean) => void;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onToggleReaction: (subjectId: string | null, content: IssueReactionContent, reacted: boolean) => void;
  onOpenExternal: (url: string) => void;
}

/** A file list filter appears once a pull request changes more files than fit at a glance. */
const FILE_FILTER_THRESHOLD = 6;

/** Whether lines are hidden above `hunk`, so its `@@` header carries information. */
function hunkHasGap(hunk: DiffHunk, previous: DiffHunk | undefined): boolean {
  if (!previous) return hunk.oldStart > 1 || hunk.newStart > 1;
  return hunk.oldStart > previous.oldStart + previous.oldCount;
}

/** Line-number gutter width: the lab's `3ch`, wider for 3+ digit line numbers. */
export function lineGutterCh(diff: ParsedDiffFile): number {
  let max = 0;
  for (const hunk of diff.hunks) {
    max = Math.max(max, hunk.oldStart + hunk.oldCount, hunk.newStart + hunk.newCount);
  }
  return Math.max(3, String(max).length + 1);
}

export function CodeTab({
  files,
  loadingFiles,
  filesError,
  viewedStates,
  canToggleViewed,
  diffsByPath,
  selectedPath,
  reviewThreads,
  canReply,
  canResolve,
  reactionsEnabled,
  onSelectFile,
  onToggleViewed,
  onReplyThread,
  onResolveThread,
  onToggleReaction,
  onOpenExternal,
}: CodeTabProps) {
  const [filter, setFilter] = useState("");
  const [treeOpen, setTreeOpen] = useState(true);
  const [wrap, setWrap] = useState(false);

  const threadsByFile = useMemo(() => {
    const map = new Map<string, PullRequestReviewThread[]>();
    for (const thread of reviewThreads) {
      const list = map.get(thread.path) ?? [];
      list.push(thread);
      map.set(thread.path, list);
    }
    return map;
  }, [reviewThreads]);

  const filteredFiles = useMemo(() => {
    const needle = filter.trim().toLowerCase();
    if (!needle) return files;
    return files.filter((f) => f.path.toLowerCase().includes(needle));
  }, [files, filter]);

  const activeFile = useMemo(
    () => files.find((f) => f.path === selectedPath) ?? filteredFiles[0] ?? null,
    [files, filteredFiles, selectedPath],
  );

  const viewedCount = useMemo(
    () => files.filter((f) => viewedStates[f.path] === "viewed").length,
    [files, viewedStates],
  );

  if (loadingFiles && files.length === 0) {
    return <LoadingRow label="Loading diff…" />;
  }
  if (filesError && files.length === 0) {
    return <p className="pr-detail-unavailable">{filesError}</p>;
  }
  if (files.length === 0) {
    return <p className="pr-detail-unavailable">No changed files.</p>;
  }

  const activeDiffState: FileDiffState | null = activeFile
    ? (diffsByPath[activeFile.path] ??
      (activeFile.patch ? { status: "loaded", diff: activeFile.patch } : { status: "idle" }))
    : null;
  const activeThreads = activeFile ? (threadsByFile.get(activeFile.path) ?? []) : [];
  const activeViewed = activeFile ? viewedStates[activeFile.path] === "viewed" : false;

  const threadProps = {
    showPath: false,
    canReply,
    canResolve,
    reactionsEnabled,
    onReplyThread,
    onResolveThread,
    onToggleReaction,
    onOpenExternal,
  };

  const renderPatch = () => {
    if (!activeFile || !activeDiffState) return null;
    const attached = new Set<string>();
    const diff = activeDiffState.diff;
    let content;
    if (activeDiffState.status === "loading") {
      content = <LoadingRow label="Loading file diff…" />;
    } else if (activeDiffState.status === "error") {
      content = <div className="pr-detail-patch-note">{activeDiffState.error}</div>;
    } else if (diff?.isBinary) {
      content = <div className="pr-detail-patch-note">Binary file changed.</div>;
    } else if (diff && diff.hunks.length > 0) {
      const language = highlightLanguage(activeFile.path);
      content = (
        <div className="pr-detail-patch-inner">
          {diff.hunks.map((hunk, hunkIdx) => (
            <Fragment key={`${hunk.header}-${hunkIdx}`}>
              {hunkHasGap(hunk, diff.hunks[hunkIdx - 1]) && (
                <div className="pr-detail-hunk">{hunk.header}</div>
              )}
              {hunk.lines.map((line, lineIdx) => {
                const matching = activeThreads.filter((thread) => {
                  if (thread.line == null) return false;
                  if (thread.side === "left") return line.oldLine === thread.line;
                  return line.newLine === thread.line;
                });
                for (const t of matching) attached.add(t.id);
                const sign = line.kind === "added" ? "+" : line.kind === "deleted" ? "-" : " ";
                return (
                  <Fragment key={lineIdx}>
                    <div className="pr-detail-line" data-change={sign}>
                      <span aria-hidden="true">{line.oldLine ?? ""}</span>
                      <span aria-hidden="true">{line.newLine ?? ""}</span>
                      <span aria-hidden="true">{sign}</span>
                      <code>
                        {line.text
                          ? highlightLine(line.text, language).map((token, i) =>
                              token.kind ? (
                                <span key={i} className={`hljs-${token.kind}`}>
                                  {token.text}
                                </span>
                              ) : (
                                <Fragment key={i}>{token.text}</Fragment>
                              ),
                            )
                          : " "}
                      </code>
                    </div>
                    {matching.length > 0 && (
                      <div className="pr-inline-threads">
                        {matching.map((thread) => (
                          <div key={thread.id} className="pr-inline-thread">
                            <ReviewThreadBody thread={thread} {...threadProps} />
                          </div>
                        ))}
                      </div>
                    )}
                  </Fragment>
                );
              })}
            </Fragment>
          ))}
        </div>
      );
    } else {
      content = (
        <div className="pr-detail-patch-note">
          <span>
            {activeDiffState.fullContentsLoaded
              ? "No textual changes in this file."
              : "Patch withheld or empty for this file."}
          </span>
          {!activeDiffState.fullContentsLoaded && (
            <button
              type="button"
              className="pr-pill"
              data-size="small"
              onClick={() => onSelectFile(activeFile.path, { forceFullContents: true })}
            >
              Load full file contents
            </button>
          )}
        </div>
      );
    }
    const unattached = activeThreads.filter((t) => !attached.has(t.id));
    const gutter = diff ? lineGutterCh(diff) : 3;
    return (
      <>
        <div
          className="pr-detail-patch"
          aria-label={`Diff for ${activeFile.path}`}
          role="region"
          tabIndex={0}
          data-wrap={wrap}
          style={{ "--pr-ln": `${gutter}ch` } as CSSProperties}
        >
          {content}
        </div>
        {unattached.length > 0 && (
          <div className="pr-inline-threads">
            <h4>{attached.size > 0 ? "Other review threads on this file" : "Review threads on this file"}</h4>
            {unattached.map((thread) => (
              <div key={thread.id} className="pr-inline-thread">
                <ReviewThreadBody thread={thread} {...threadProps} />
              </div>
            ))}
          </div>
        )}
      </>
    );
  };

  return (
    <section className="pr-detail-code-section" aria-label="Pull request code">
      <div className="pr-detail-toolbar">
        <strong>
          {files.length} changed {files.length === 1 ? "file" : "files"}
        </strong>
        {canToggleViewed && (
          <span>
            {viewedCount}/{files.length} viewed
          </span>
        )}
        <div className="pr-detail-tools">
          <Tool
            icon="files"
            label="Show changed file list"
            aria-pressed={treeOpen}
            onClick={() => setTreeOpen(!treeOpen)}
          />
          <Tool
            icon="wrap-lines"
            label="Wrap diff lines"
            aria-pressed={wrap}
            onClick={() => setWrap(!wrap)}
          />
        </div>
      </div>
      <div className="pr-detail-code">
        {treeOpen && (
          <nav className="pr-detail-files" aria-label="Changed files">
            {files.length > FILE_FILTER_THRESHOLD && (
              <label className="search pr-detail-files-filter">
                <Icon name="search" />
                <input
                  type="search"
                  aria-label="Filter changed files"
                  placeholder="Filter files"
                  value={filter}
                  onChange={(e) => setFilter(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") setFilter("");
                  }}
                />
              </label>
            )}
            {filteredFiles.map((file) => {
              const viewed = viewedStates[file.path] === "viewed";
              const unresolved = (threadsByFile.get(file.path) ?? []).filter(
                (t) => !t.isResolved,
              ).length;
              const loadedDiff = diffsByPath[file.path]?.diff ?? file.patch;
              const adds = file.hasHostCounts ? file.additions : (loadedDiff?.additions ?? 0);
              const dels = file.hasHostCounts ? file.deletions : (loadedDiff?.deletions ?? 0);
              return (
                <button
                  key={file.path}
                  type="button"
                  aria-label={`View diff for ${file.path}`}
                  title={file.path}
                  aria-pressed={file.path === activeFile?.path}
                  onClick={() => onSelectFile(file.path)}
                >
                  <Icon name={viewed ? "check" : "file-diff"} />
                  <span dir="rtl">
                    <bdi>{file.path}</bdi>
                  </span>
                  {unresolved > 0 && (
                    <span className="pr-detail-file-threads" title={`${unresolved} unresolved`}>
                      <Icon name="thread" />
                      {unresolved}
                    </span>
                  )}
                  <Counts added={adds} removed={dels} />
                </button>
              );
            })}
            {filteredFiles.length === 0 && (
              <p className="pr-detail-unavailable">No files match.</p>
            )}
          </nav>
        )}
        <div className="pr-detail-file">
          {activeFile ? (
            <>
              <div className="pr-detail-file-head">
                <strong>{activeFile.path}</strong>
                {activeDiffState?.diff?.approximate && <small>Approximate diff</small>}
                {canToggleViewed && (
                  <label>
                    <input
                      type="checkbox"
                      checked={activeViewed}
                      onChange={() => onToggleViewed(activeFile.path, !activeViewed)}
                    />{" "}
                    Viewed
                  </label>
                )}
              </div>
              {renderPatch()}
            </>
          ) : (
            <p className="pr-detail-unavailable">No changed files.</p>
          )}
        </div>
      </div>
    </section>
  );
}
