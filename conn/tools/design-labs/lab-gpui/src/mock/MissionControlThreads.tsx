// What people say on a pull request, in the Timeline and on a file in Code: comments, review
// threads and reactions.
import { useState, type ReactNode } from "react";
import { InlineIconButton } from "./Button";
import { Glyph } from "./Glyph";
import { Menu } from "./Menu";
import { PropertyLink } from "./MissionControlProperties";
import { Prose } from "./MissionControlProse";
import { Row } from "./MissionControlRows";
import { formatAge, type PullRequestComment, type PullRequestThread } from "./pullRequestFixture";
import "./MissionControlThreads.css";

const REACTIONS = {
  "👍": "Thumbs up",
  "👎": "Thumbs down",
  "😄": "Laugh",
  "🎉": "Hooray",
  "😕": "Confused",
  "❤️": "Heart",
  "🚀": "Rocket",
  "👀": "Eyes",
};

export const Age = ({ minutes }: { minutes: number }) => <time>{formatAge(minutes)}</time>;

export function Reactions({ reactions = [] }: { reactions?: PullRequestComment["reactions"] }) {
  const [own, setOwn] = useState<Record<string, boolean>>({});
  const all = Object.entries(REACTIONS).map(([emoji, name]) => {
    const saved = reactions.find((reaction) => reaction.emoji === emoji);
    const mine = own[emoji] ?? saved?.mine ?? false;
    return {
      emoji,
      name,
      mine,
      count: (saved?.count ?? 0) + Number(mine) - Number(saved?.mine ?? false),
      toggle: () => setOwn({ ...own, [emoji]: !mine }),
    };
  });
  return (
    <div className="mc-reactions">
      {all
        .filter(({ count }) => count > 0)
        .map(({ emoji, name, mine, count, toggle }) => (
          <button key={emoji} type="button" aria-pressed={mine} aria-label={`${name}, ${count}`} data-tip={name} onClick={toggle}>
            {emoji} {count}
          </button>
        ))}
      <Menu
        label="Add reaction"
        align="start"
        entries={all.map(({ emoji, name, mine, toggle }) => ({ label: `${emoji} ${name}`, checked: mine, run: toggle }))}
      >
        {(opener) => <InlineIconButton icon="react" label="Add reaction" {...opener} />}
      </Menu>
    </div>
  );
}

/** A comment's words and its reactions. */
export const Said = ({ comment }: { comment: PullRequestComment }) => (
  <div className="mc-said">
    <Prose source={comment.body} />
    <Reactions reactions={comment.reactions} />
  </div>
);

/** A review thread as a row: the line it is about, then who said what. */
export function ThreadRow({ thread, title, onOpen }: { thread: PullRequestThread; title: ReactNode; onOpen: () => void }) {
  return (
    <Row
      icon={<Glyph name="thread" />}
      title={
        <PropertyLink onClick={onOpen} tip="Open this line in Code">
          <span className="mc-cut">{title}</span>
        </PropertyLink>
      }
      detail={thread.resolved ? "Resolved" : thread.outdated ? "Outdated" : <span className="mc-warn">Unresolved</span>}
      end={<Age minutes={thread.comments[0]!.minutesAgo} />}
    >
      {thread.comments.map((comment, index) => (
        <div key={comment.id} className="mc-reply">
          <span>{comment.author}</span>
          {index > 0 && (
            <>
              <span className="mc-row-gap"> </span>
              <span className="mc-row-detail">
                <Age minutes={comment.minutesAgo} />
              </span>
            </>
          )}
          <Said comment={comment} />
        </div>
      ))}
    </Row>
  );
}
