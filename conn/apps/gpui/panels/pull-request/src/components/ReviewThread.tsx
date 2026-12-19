import { Icon } from "@/components/Icon";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import { formatRelativeTime } from "@/lib/prLogic";
import type { IssueReactionContent, PullRequestReviewThread } from "@/types";

export interface ReviewThreadProps {
  thread: PullRequestReviewThread;
  /** Shows the `path:line` link (Timeline); the Code tab omits it. */
  showPath: boolean;
  reactionsEnabled: boolean;
  onJumpToFile?: (path: string) => void;
  /**
   * Opens the thread's line in Conn's native Code view. Absent when the host does not declare
   * the handoff: replying, resolving and drafting review comments happen there, not here.
   */
  onOpenInCode?: (thread: PullRequestReviewThread) => void;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onOpenExternal: (url: string) => void;
}

/** One review thread, read-only: its location and state, and its comments with reactions. */
export function ReviewThreadBody({
  thread,
  showPath,
  reactionsEnabled,
  onJumpToFile,
  onOpenInCode,
  onToggleReaction,
  onOpenExternal,
}: ReviewThreadProps) {
  const location = `${thread.path}${thread.line ? `:${thread.line}` : ""}`;
  return (
    <>
      <div className="pr-thread-head">
        {showPath ? (
          <button
            type="button"
            className="pr-thread-path"
            title={`Show ${thread.path} in the changed files`}
            onClick={() => onJumpToFile?.(thread.path)}
          >
            {location}
          </button>
        ) : (
          <strong className="pr-muted">{thread.line ? `Line ${thread.line}` : "File comment"}</strong>
        )}
        {thread.isOutdated && <span className="pr-thread-tag">Outdated</span>}
        {thread.isResolved && (
          <span className="pr-thread-tag" data-tone="success">
            Resolved
          </span>
        )}
        {onOpenInCode && (
          <button
            type="button"
            className="pr-thread-resolve"
            aria-label={`Open ${location} in Code`}
            onClick={() => onOpenInCode(thread)}
          >
            <Icon name="file-code" />
            Open in Code
          </button>
        )}
      </div>
      {thread.comments.map((comment) => (
        <div key={comment.id} className="pr-thread-comment">
          <strong>{comment.author?.login ?? "unknown"}</strong>
          <small className="pr-inline-time">{formatRelativeTime(comment.createdAt)}</small>
          <MarkdownBody content={comment.body} onOpenExternal={onOpenExternal} />
          <ReactionsBar
            reactions={comment.reactions}
            enabled={reactionsEnabled}
            onToggle={(content, reacted) => onToggleReaction(comment.id, content, reacted)}
          />
        </div>
      ))}
    </>
  );
}
