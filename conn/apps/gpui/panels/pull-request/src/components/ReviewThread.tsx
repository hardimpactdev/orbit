import { useState } from "react";
import { Icon } from "@/components/Icon";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import { formatRelativeTime } from "@/lib/prLogic";
import type { IssueReactionContent, PullRequestReviewThread } from "@/types";

export interface ReviewThreadProps {
  thread: PullRequestReviewThread;
  /** Shows the `path:line` link (Timeline); the Code tab omits it. */
  showPath: boolean;
  canReply: boolean;
  canResolve: boolean;
  reactionsEnabled: boolean;
  onJumpToFile?: (path: string) => void;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onOpenExternal: (url: string) => void;
}

/** One review thread: its location and state, comments with reactions, a reply field. */
export function ReviewThreadBody({
  thread,
  showPath,
  canReply,
  canResolve,
  reactionsEnabled,
  onJumpToFile,
  onReplyThread,
  onResolveThread,
  onToggleReaction,
  onOpenExternal,
}: ReviewThreadProps) {
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);

  const submitReply = async () => {
    const body = draft.trim();
    if (!body) return;
    setBusy(true);
    try {
      await onReplyThread(thread.id, body);
      setDraft("");
    } catch {
      // App.tsx surfaces the error notice; keep the draft for a retry.
    } finally {
      setBusy(false);
    }
  };

  const location = `${thread.path}${thread.line ? `:${thread.line}` : ""}`;
  return (
    <>
      <div className="pr-thread-head">
        {showPath ? (
          <button
            type="button"
            className="pr-thread-path"
            title={`Open ${location} in Code`}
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
        {canResolve && thread.canResolve !== false && (
          <button
            type="button"
            className="pr-thread-resolve"
            disabled={busy}
            onClick={async () => {
              setBusy(true);
              try {
                await onResolveThread(thread.id, !thread.isResolved);
              } finally {
                setBusy(false);
              }
            }}
          >
            {thread.isResolved ? "Unresolve" : "Resolve"}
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
      {canReply && (
        <div className="pr-thread-reply">
          <input
            type="text"
            className="pr-field"
            aria-label={`Reply to ${location}`}
            placeholder="Reply…"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                void submitReply();
              }
            }}
          />
          <button
            type="button"
            className="tool"
            title="Send reply"
            aria-label="Send reply"
            disabled={busy || !draft.trim()}
            onClick={() => void submitReply()}
          >
            <Icon name={busy ? "spinner" : "send"} className={busy ? "pr-spin" : undefined} />
          </button>
        </div>
      )}
    </>
  );
}
