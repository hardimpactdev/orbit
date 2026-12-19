import { type ReactNode, useCallback, useMemo, useRef, useState } from "react";
import { LoadingRow } from "@/components/EmptyState";
import { Icon, Tool } from "@/components/Icon";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import { ReviewThreadBody } from "@/components/ReviewThread";
import type { SuperheroIconName } from "@/lib/icons";
import {
  availableReviewVerdicts,
  canSubmitReview,
  formatRelativeTime,
  summarizeChecks,
} from "@/lib/prLogic";
import { useDismiss } from "@/lib/useDismiss";
import type {
  IssueReactionContent,
  PullRequestActivity,
  PullRequestDetail,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
} from "@/types";

interface TimelineTabProps {
  detail: PullRequestDetail;
  activity: PullRequestActivity | null;
  loadingActivity: boolean;
  onAddComment: (body: string) => Promise<void>;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onSubmitReview: (verdict: PullRequestReviewVerdict, body: string) => Promise<void>;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onFixReviewThreads?: (threads: PullRequestReviewThread[]) => void;
  onOpenExternal: (url: string) => void;
  onJumpToFile: (path: string) => void;
}

type TimelineFilter = "all" | "unresolved" | "comments" | "commits";

interface TimelineEvent {
  key: string;
  time: number;
  icon: SuperheroIconName;
  content: ReactNode;
}

const VERDICT_LABELS: Record<PullRequestReviewVerdict, string> = {
  approve: "Approve",
  comment: "Comment",
  "request-changes": "Request changes",
};

function timeOf(iso: string | null | undefined): number {
  const ts = iso ? Date.parse(iso) : Number.NaN;
  return Number.isNaN(ts) ? 0 : ts;
}

/** The lab's closing status line: the checks result while open, else the PR state. */
function statusLine(detail: PullRequestDetail): string {
  if (detail.state === "merged") return "Merged";
  if (detail.state === "closed") return "Closed";
  if (detail.isDraft) return "Draft";
  const checks = summarizeChecks(detail.checks);
  if (checks.total === 0) return "Open";
  if (checks.failing > 0) return "Checks failed";
  if (checks.pending > 0) return "Checks running";
  return "Checks passed";
}

export function TimelineTab({
  detail,
  activity,
  loadingActivity,
  onAddComment,
  onReplyThread,
  onResolveThread,
  onSubmitReview,
  onToggleReaction,
  onFixReviewThreads,
  onOpenExternal,
  onJumpToFile,
}: TimelineTabProps) {
  const [filter, setFilter] = useState<TimelineFilter>("all");
  const [filterOpen, setFilterOpen] = useState(false);
  const [newestFirst, setNewestFirst] = useState(false);
  const [commentText, setCommentText] = useState("");
  const [submittingComment, setSubmittingComment] = useState(false);
  const [reviewOpen, setReviewOpen] = useState(false);
  const verdicts = useMemo(() => availableReviewVerdicts(detail), [detail]);
  const [verdict, setVerdict] = useState<PullRequestReviewVerdict>(verdicts[0] ?? "comment");
  const [reviewBody, setReviewBody] = useState("");
  const [submittingReview, setSubmittingReview] = useState(false);
  const filterRef = useRef<HTMLDivElement>(null);
  const closeFilter = useCallback(() => setFilterOpen(false), []);
  useDismiss(filterOpen, filterRef, closeFilter);

  const canComment = detail.capabilities.comment && detail.viewerPermissions.comment;
  const canReply = detail.capabilities.review.reply && detail.viewerPermissions.comment;
  const canResolve = detail.capabilities.review.resolve && detail.viewerPermissions.resolve;
  const reactionsEnabled = Boolean(detail.capabilities.reactions);

  const reviewThreads = activity?.reviewThreads ?? [];
  const unresolvedThreads = useMemo(
    () => reviewThreads.filter((t) => !t.isResolved),
    [reviewThreads],
  );
  const comments = activity?.comments ?? [];
  const commits = activity?.commits ?? [];

  const effectiveVerdict = verdicts.includes(verdict) ? verdict : (verdicts[0] ?? "comment");
  const reviewValid =
    verdicts.length > 0 && canSubmitReview(effectiveVerdict, reviewBody, detail.provider);

  const handlePostComment = async () => {
    const trimmed = commentText.trim();
    if (!trimmed) return;
    setSubmittingComment(true);
    try {
      await onAddComment(trimmed);
      setCommentText("");
    } catch {
      // App.tsx surfaces the error notice; preserve draft text for retry.
    } finally {
      setSubmittingComment(false);
    }
  };

  const handleReviewSubmit = async () => {
    if (!reviewValid) return;
    setSubmittingReview(true);
    try {
      await onSubmitReview(effectiveVerdict, reviewBody.trim());
      setReviewBody("");
      setReviewOpen(false);
    } catch {
      // App.tsx surfaces the error notice; keep the review composer open for retry.
    } finally {
      setSubmittingReview(false);
    }
  };

  const filterOptions: Array<{ id: TimelineFilter; label: string; count: number | null }> = [
    { id: "all", label: "All", count: null },
    { id: "unresolved", label: "Unresolved", count: unresolvedThreads.length },
    { id: "comments", label: "Comments", count: comments.length },
    { id: "commits", label: "Commits", count: commits.length },
  ];

  const events: TimelineEvent[] = [];
  const author = detail.author?.login ?? activity?.author?.login ?? "Someone";
  if (filter === "all") {
    events.push({
      key: "opened",
      time: timeOf(detail.createdAt),
      icon: "pull-request",
      content: (
        <>
          <strong>{author}</strong> opened{" "}
          {detail.isDraft ? "a draft pull request" : "the pull request"}.
        </>
      ),
    });
  }
  if (filter === "all" || filter === "comments") {
    for (const comment of comments) {
      events.push({
        key: `comment:${comment.id}`,
        time: timeOf(comment.createdAt),
        icon: "comment-text",
        content: (
          <>
            <strong>{comment.author?.login ?? "unknown"}</strong>
            {comment.reviewState && (
              <span className="pr-muted"> · {comment.reviewState.replaceAll("_", " ").toLowerCase()}</span>
            )}
            <small className="pr-inline-time">{formatRelativeTime(comment.createdAt)}</small>
            <MarkdownBody content={comment.body} onOpenExternal={onOpenExternal} />
            <ReactionsBar
              reactions={comment.reactions}
              enabled={reactionsEnabled}
              onToggle={(content, reacted) => onToggleReaction(comment.id, content, reacted)}
            />
          </>
        ),
      });
    }
  }
  if (filter === "all" || filter === "unresolved") {
    for (const thread of filter === "unresolved" ? unresolvedThreads : reviewThreads) {
      events.push({
        key: `thread:${thread.id}`,
        time: timeOf(thread.comments[0]?.createdAt),
        icon: "thread",
        content: (
          <ReviewThreadBody
            thread={thread}
            showPath
            canReply={canReply}
            canResolve={canResolve}
            reactionsEnabled={reactionsEnabled}
            onJumpToFile={onJumpToFile}
            onReplyThread={onReplyThread}
            onResolveThread={onResolveThread}
            onToggleReaction={onToggleReaction}
            onOpenExternal={onOpenExternal}
          />
        ),
      });
    }
  }
  if (filter === "all" || filter === "commits") {
    for (const commit of commits) {
      events.push({
        key: `commit:${commit.oid}`,
        time: timeOf(commit.committedDate),
        icon: "commit",
        content: (
          <>
            <strong>{commit.messageHeadline}</strong>
            <small>
              <code className="pr-sha">{commit.oid.slice(0, 7)}</code> ·{" "}
              {formatRelativeTime(commit.committedDate)}
            </small>
          </>
        ),
      });
    }
  }
  events.sort((a, b) => a.time - b.time);
  if (filter === "all") {
    events.push({
      key: "status",
      time: Number.POSITIVE_INFINITY,
      icon: detail.state === "merged" ? "merge" : "clock",
      content: (
        <>
          <strong>{statusLine(detail)}</strong>
          <small>{formatRelativeTime(detail.updatedAt)}</small>
        </>
      ),
    });
  }
  if (newestFirst) events.reverse();

  const summaryParts = [
    `${comments.length} ${comments.length === 1 ? "comment" : "comments"}`,
    unresolvedThreads.length > 0
      ? `${unresolvedThreads.length} unresolved ${unresolvedThreads.length === 1 ? "thread" : "threads"}`
      : null,
    `${commits.length} ${commits.length === 1 ? "commit" : "commits"}`,
  ].filter(Boolean);

  // The lab's timeline has no toolbar; show it only when it has a job: a review to submit,
  // threads to fix, or more than one kind of activity to filter.
  const showToolbar =
    verdicts.length > 0 ||
    unresolvedThreads.length > 0 ||
    reviewThreads.length > 0 ||
    commits.length > 0 ||
    filter !== "all";

  return (
    <section className="pr-detail-activity" aria-label="Pull request timeline">
      {showToolbar && (
        <div className="pr-detail-toolbar">
          <div className="pr-activity-heading">
            <strong>Timeline</strong>
            <small>{summaryParts.join(" · ")}</small>
          </div>
          {unresolvedThreads.length > 0 && onFixReviewThreads && (
            <button type="button" onClick={() => onFixReviewThreads(unresolvedThreads)}>
              <Icon name="ai" />
              Fix comments
            </button>
          )}
          {verdicts.length > 0 && (
            <button
              type="button"
              aria-expanded={reviewOpen}
              onClick={() => setReviewOpen((open) => !open)}
            >
              <Icon name="check-circle" />
              Review
            </button>
          )}
          <div className="pr-anchor" ref={filterRef}>
            <Tool
              icon="filter"
              label="Filter timeline"
              aria-haspopup="true"
              aria-expanded={filterOpen}
              onClick={() => setFilterOpen((open) => !open)}
            />
            {filterOpen && (
              <div className="pr-check-filter" role="group" aria-label="Timeline events">
                {filterOptions.map((option) => (
                  <button
                    key={option.id}
                    type="button"
                    aria-pressed={option.id === filter}
                    onClick={() => {
                      setFilter(option.id);
                      setFilterOpen(false);
                    }}
                  >
                    {option.count === null ? option.label : `${option.label} · ${option.count}`}
                    {option.id === filter && <Icon name="check" />}
                  </button>
                ))}
              </div>
            )}
          </div>
        </div>
      )}

      {reviewOpen && verdicts.length > 0 && (
        <div className="pr-review-panel">
          <div className="pr-segmented" role="group" aria-label="Review verdict">
            {verdicts.map((v) => (
              <button
                key={v}
                type="button"
                aria-pressed={effectiveVerdict === v}
                onClick={() => setVerdict(v)}
              >
                {VERDICT_LABELS[v]}
              </button>
            ))}
          </div>
          <textarea
            rows={3}
            className="pr-field"
            aria-label="Review summary"
            value={reviewBody}
            onChange={(e) => setReviewBody(e.target.value)}
            placeholder={
              effectiveVerdict === "approve" ? "Optional approval note…" : "Write review summary…"
            }
          />
          <div className="pr-composer-actions">
            <button
              type="button"
              className="pr-pill"
              data-size="small"
              onClick={() => setReviewOpen(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              className="pr-pill"
              data-size="small"
              data-variant="primary"
              disabled={!reviewValid || submittingReview}
              onClick={() => void handleReviewSubmit()}
            >
              {submittingReview && <Icon name="spinner" className="pr-spin" />}
              Submit review
            </button>
          </div>
        </div>
      )}

      <div className="pr-activity-body pr-timeline">
        <button
          type="button"
          className="pr-timeline-order"
          onClick={() => setNewestFirst((v) => !v)}
        >
          {newestFirst ? "Newest first" : "Oldest first"}
          <Icon name="device-rotate" />
        </button>
        {loadingActivity && !activity ? (
          <LoadingRow label="Loading timeline…" />
        ) : events.length === 0 ? (
          <p className="pr-muted">
            {filter === "unresolved" ? "All review threads are resolved." : "Nothing to show yet."}
          </p>
        ) : (
          <ol className="ios-pr-timeline">
            {events.map((event) => (
              <li key={event.key}>
                <Icon name={event.icon} />
                <div>{event.content}</div>
              </li>
            ))}
          </ol>
        )}
      </div>

      {canComment && (
        <div className="pr-composer">
          <textarea
            rows={2}
            className="pr-field"
            aria-label="Comment"
            value={commentText}
            onChange={(e) => setCommentText(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                e.preventDefault();
                void handlePostComment();
              }
            }}
            placeholder="Leave a comment"
          />
          <div className="pr-composer-actions">
            <small>⌘↵ to send</small>
            <button
              type="button"
              className="pr-pill"
              data-size="small"
              data-variant="primary"
              disabled={submittingComment || !commentText.trim()}
              onClick={() => void handlePostComment()}
            >
              <Icon
                name={submittingComment ? "spinner" : "send"}
                className={submittingComment ? "pr-spin" : undefined}
              />
              Comment
            </button>
          </div>
        </div>
      )}
    </section>
  );
}
