// The Timeline tab of Mission Control's pull request page.
import { useState, type FormEvent, type ReactNode } from "react";
import { Button } from "./Button";
import { TextArea } from "./Field";
import { Glyph } from "./Glyph";
import { Menu } from "./Menu";
import { Nothing, Row, Rows } from "./MissionControlRows";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarSpacer, PanelBarText } from "./PanelBar";
import { Age, Said, ThreadRow } from "./MissionControlThreads";
import { checksSummary, commentCount, ordinal, type PullRequestComment, type PullRequestRecord } from "./pullRequestFixture";
import { StateIcon, type StateName } from "./StateIcon";
import "./MissionControlTimeline.css";

const plural = (count: number, word: string) => `${count} ${word}${count === 1 ? "" : "s"}`;
/** A comment with a verdict is a review, and has the verdict's own icon. */
const verdicts: Readonly<Record<string, StateName>> = { approved: "passed", "changes requested": "failed" };

/** Where the pull request stands now. */
function standing(pr: PullRequestRecord): { state: StateName; words: string } {
  if (pr.queue) return { state: "queued", words: `In merge queue · ${ordinal(pr.queue)} in line` };
  if (pr.state !== "open") return { state: pr.state, words: { draft: "Draft", merged: "Merged", closed: "Closed" }[pr.state] };
  const checks = checksSummary(pr);
  return checks ? { state: checks.result, words: `Checks ${checks.result}` } : { state: "open", words: "Open" };
}

type Filter = "all" | "unresolved" | "comments" | "commits";

export function Timeline({
  pr,
  onComment,
  onJump,
}: {
  pr: PullRequestRecord;
  onComment: (comment: PullRequestComment) => void;
  onJump: (path: string) => void;
}) {
  const [filter, setFilter] = useState<Filter>("all");
  const [newestFirst, setNewestFirst] = useState(false);
  const [draft, setDraft] = useState("");
  const { comments = [], threads = [], commits = [] } = pr;
  const unresolved = threads.filter((thread) => !thread.resolved);
  const shows = (...filters: Filter[]) => filter === "all" || filters.includes(filter);
  const events: { minutesAgo: number; row: ReactNode }[] = [
    ...(shows()
      ? [
          {
            minutesAgo: pr.created,
            row: (
              <Row
                key="opened"
                icon={<Glyph name="pull-request" />}
                title={pr.author}
                detail={`opened ${pr.state === "draft" ? "a draft" : "the pull request"}`}
                end={<Age minutes={pr.created} />}
              />
            ),
          },
        ]
      : []),
    ...(shows("comments") ? comments : []).map((comment) => {
      const verdict = comment.review && verdicts[comment.review];
      return {
        minutesAgo: comment.minutesAgo,
        row: (
          <Row
            key={comment.id}
            icon={verdict ? <StateIcon state={verdict} /> : <Glyph name="comment-text" />}
            title={comment.author}
            detail={comment.review ?? "commented"}
            end={<Age minutes={comment.minutesAgo} />}
          >
            <Said comment={comment} />
          </Row>
        ),
      };
    }),
    ...(shows("unresolved") ? (filter === "all" ? threads : unresolved) : []).map((thread) => ({
      minutesAgo: thread.comments[0]!.minutesAgo,
      row: (
        <ThreadRow
          key={thread.id}
          thread={thread}
          title={`${thread.path}:${thread.line}`}
          onOpen={() => onJump(thread.path)}
        />
      ),
    })),
    ...(shows("commits") ? commits : []).map((commit) => ({
      minutesAgo: commit.minutesAgo,
      row: (
        <Row
          key={commit.sha}
          icon={<Glyph name="commit" />}
          title={commit.title}
          detail={<code>{commit.sha.slice(0, 7)}</code>}
          end={<Age minutes={commit.minutesAgo} />}
        />
      ),
    })),
  ].sort((a, b) => b.minutesAgo - a.minutesAgo);
  if (shows()) {
    const now = standing(pr);
    events.push({
      minutesAgo: 0,
      row: <Row key="now" icon={<StateIcon state={now.state} />} title={now.words} end={<Age minutes={pr.updated} />} />,
    });
  }
  if (newestFirst) events.reverse();

  const choice = (id: Filter, label: string, count: number) => ({
    label,
    hint: String(count),
    checked: filter === id,
    run: () => setFilter(id),
  });
  function send(event?: FormEvent) {
    event?.preventDefault();
    const body = draft.trim();
    if (!body) return;
    onComment({ id: `sent-${comments.length}`, author: "you", body, minutesAgo: 0 });
    setDraft("");
  }
  const said = commentCount(pr);
  return (
    <section aria-label="Timeline">
      <PanelBar line label="Timeline toolbar" className="mc-tab-bar">
        <PanelBarText>
          {[
            plural(said, "comment"),
            unresolved.length > 0 && `${unresolved.length} unresolved`,
            commits.length > 0 && plural(commits.length, "commit"),
          ]
            .filter(Boolean)
            .join(" · ")}
        </PanelBarText>
        <PanelBarSpacer />
        <PanelBarGroup>
          {unresolved.length > 0 && (
            <PanelBarButton icon="ai" label="Fix comments">
              Fix comments
            </PanelBarButton>
          )}
          <Menu
            label="Filter timeline"
            entries={[
              { label: "All", checked: filter === "all", run: () => setFilter("all") },
              choice("comments", "Comments", comments.length),
              choice("unresolved", "Unresolved threads", unresolved.length),
              choice("commits", "Commits", commits.length),
              "separator",
              { label: "Newest first", checked: newestFirst, run: () => setNewestFirst(!newestFirst) },
            ]}
          >
            {(opener) => <PanelBarButton icon="filter" label="Filter timeline" {...opener} />}
          </Menu>
        </PanelBarGroup>
      </PanelBar>
      {events.length ? <Rows>{events.map((event) => event.row)}</Rows> : <Nothing>Nothing to show.</Nothing>}
      <form className="mc-composer" onSubmit={send}>
        <TextArea
          label="Comment"
          rows={2}
          placeholder="Leave a comment"
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if ((event.metaKey || event.ctrlKey) && event.key === "Enter") send();
          }}
        />
        <div>
          <Button type="submit" variant="primary" disabled={!draft.trim()}>
            Comment
          </Button>
          <small>⌘↵ to send</small>
        </div>
      </form>
    </section>
  );
}
