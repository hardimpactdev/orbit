import { useMemo, useRef, useState } from "react";
import { Counts } from "@/components/Counts";
import { LoadingRow } from "@/components/EmptyState";
import { Icon, Tool } from "@/components/Icon";
import { ReviewThreadBody } from "@/components/ReviewThread";
import type { CodeFileEntry } from "@/lib/diff";
import type {
  IssueReactionContent,
  PullRequestDiffSide,
  PullRequestFileViewedState,
  PullRequestReviewThread,
  ReviewDiffChangeType,
} from "@/types";

/** Where in a changed file to open native Code, and the panel's scroll offset to return to. */
export interface CodeOpenRequest {
  file: CodeFileEntry;
  line: number | null;
  side: PullRequestDiffSide | null;
  scrollTop: number | null;
}

interface CodeTabProps {
  files: CodeFileEntry[];
  loadingFiles: boolean;
  filesError: string | null;
  viewedStates: Record<string, PullRequestFileViewedState>;
  canToggleViewed: boolean;
  selectedPath: string | null;
  reviewThreads: PullRequestReviewThread[];
  reactionsEnabled: boolean;
  /**
   * Opens a file (and line) in Conn's native Code view. Absent when the host does not declare
   * the handoff; the action is then hidden, never left to fail.
   */
  onOpenInCode?: (request: CodeOpenRequest) => void;
  onSelectFile: (path: string) => void;
  onToggleViewed: (path: string, viewed: boolean) => void;
  onToggleReaction: (subjectId: string | null, content: IssueReactionContent, reacted: boolean) => void;
  onOpenExternal: (url: string) => void;
}

/** A file list filter appears once a pull request changes more files than fit at a glance. */
const FILE_FILTER_THRESHOLD = 6;

const CHANGE_LABELS: Record<ReviewDiffChangeType, string> = {
  change: "Modified",
  "rename-pure": "Renamed",
  "rename-changed": "Renamed",
  new: "Added",
  deleted: "Deleted",
};

/** Whether the host diff reported this file, so its change type and paths are known. */
export function isHandoffFile(file: CodeFileEntry): boolean {
  return file.hasHostCounts;
}

/** The scroll offset of the panel's scroll container around `element`. */
function scrollTopAround(element: HTMLElement | null): number | null {
  const scroller = element?.closest?.(".pr-scroll");
  return scroller instanceof HTMLElement ? scroller.scrollTop : null;
}

export function CodeTab({
  files,
  loadingFiles,
  filesError,
  viewedStates,
  canToggleViewed,
  selectedPath,
  reviewThreads,
  reactionsEnabled,
  onOpenInCode,
  onSelectFile,
  onToggleViewed,
  onToggleReaction,
  onOpenExternal,
}: CodeTabProps) {
  const [filter, setFilter] = useState("");
  const [treeOpen, setTreeOpen] = useState(true);
  const sectionRef = useRef<HTMLElement>(null);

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
    return <LoadingRow label="Loading changed files…" />;
  }
  if (filesError && files.length === 0) {
    return <p className="pr-detail-unavailable">{filesError}</p>;
  }
  if (files.length === 0) {
    return <p className="pr-detail-unavailable">No changed files.</p>;
  }

  const activeThreads = activeFile ? (threadsByFile.get(activeFile.path) ?? []) : [];
  const activeViewed = activeFile ? viewedStates[activeFile.path] === "viewed" : false;
  const canOpenActive = Boolean(onOpenInCode && activeFile && isHandoffFile(activeFile));

  const open = (file: CodeFileEntry, thread?: PullRequestReviewThread) => {
    onOpenInCode?.({
      file,
      line: thread?.line ?? null,
      side: thread?.line ? thread.side : null,
      scrollTop: scrollTopAround(sectionRef.current),
    });
  };

  return (
    <section ref={sectionRef} className="pr-detail-code-section" aria-label="Pull request code">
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
              const adds = file.hasHostCounts ? file.additions : (file.patch?.additions ?? 0);
              const dels = file.hasHostCounts ? file.deletions : (file.patch?.deletions ?? 0);
              return (
                <button
                  key={file.path}
                  type="button"
                  aria-label={`Show ${file.path}`}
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
                {activeFile.hasHostCounts && <small>{CHANGE_LABELS[activeFile.changeType]}</small>}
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
              <div className="pr-detail-patch-note">
                {activeFile.changeType.startsWith("rename") && activeFile.oldPath !== activeFile.path && (
                  <span>Renamed from {activeFile.oldPath}.</span>
                )}
                {activeFile.patch?.isBinary && <span>Binary file.</span>}
                {canOpenActive ? (
                  <button
                    type="button"
                    className="pr-pill"
                    data-size="small"
                    data-variant="primary"
                    onClick={() => open(activeFile)}
                  >
                    <Icon name="file-code" />
                    Open in Code
                  </button>
                ) : (
                  <span>Review this file's changes in Conn's Code view.</span>
                )}
              </div>
              {activeThreads.length > 0 && (
                <div className="pr-inline-threads">
                  <h4>Review threads on this file</h4>
                  {activeThreads.map((thread) => (
                    <div key={thread.id} className="pr-inline-thread">
                      <ReviewThreadBody
                        thread={thread}
                        showPath={false}
                        reactionsEnabled={reactionsEnabled}
                        onOpenInCode={
                          canOpenActive && thread.line ? () => open(activeFile, thread) : undefined
                        }
                        onToggleReaction={onToggleReaction}
                        onOpenExternal={onOpenExternal}
                      />
                    </div>
                  ))}
                </div>
              )}
            </>
          ) : (
            <p className="pr-detail-unavailable">No changed files.</p>
          )}
        </div>
      </div>
    </section>
  );
}
