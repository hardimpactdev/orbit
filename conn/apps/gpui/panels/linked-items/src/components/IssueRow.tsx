import { formatRelativeTime } from "@/lib/linkedItems";
import { issueStatus } from "@/lib/presentation";
import type { IssueDetailSummary, ThreadIssueLink } from "@/types";
import { StatusMark } from "./chrome";
import { Icon } from "./Icon";
import { MetaDot, RowShell, RowTrailing } from "./rows";

/**
 * A linked issue: the tracker state glyph and 14/20 title on the 20px rail, then the issue key,
 * the tracker's state name, author and comment count on the 13/18 metadata line.
 */
export function IssueRow({
  issue,
  detail,
  index,
  nowMs,
  onOpen,
}: {
  issue: ThreadIssueLink;
  detail: IssueDetailSummary | undefined;
  index: number;
  nowMs: number;
  onOpen: () => void;
}) {
  const status = issueStatus(detail);
  const title = detail?.title || issue.title;
  const updatedRel = formatRelativeTime(detail?.updatedAt ?? issue.linkedAt, nowMs);
  const comments = typeof detail?.commentCount === "number" ? detail.commentCount : 0;
  return (
    <li>
      <RowShell
        id={`linked-items.issue.${index}`}
        active={false}
        openLabel={`Open ${issue.displayKey}: ${title}`}
        openTooltip={title}
        onOpen={onOpen}
        lead={<StatusMark status={status} />}
        title={title}
        meta={
          <>
            <span className="shrink-0">{issue.displayKey}</span>
            {detail?.state.name ? (
              <>
                <MetaDot />
                <span className="min-w-0 truncate">{detail.state.name}</span>
              </>
            ) : null}
            {detail?.author?.login ? (
              <>
                <MetaDot />
                <span className="min-w-0 truncate">@{detail.author.login}</span>
              </>
            ) : null}
            {comments > 0 ? (
              <>
                <MetaDot />
                <span
                  className="inline-flex shrink-0 items-center gap-1"
                  aria-label={`${comments} ${comments === 1 ? "comment" : "comments"}`}
                >
                  <Icon name="comment" size={12} />
                  {comments}
                </span>
              </>
            ) : null}
          </>
        }
        trailing={<RowTrailing age={updatedRel} />}
      />
    </li>
  );
}
