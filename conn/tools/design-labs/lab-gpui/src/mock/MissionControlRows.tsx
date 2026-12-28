// The one list of Mission Control's tabs: checks, files, agents, evidence, objectives and the
// timeline. An icon in the property icons' column, words from where the property labels start, and
// what belongs to the end at the page's right inset.
import type { ReactNode } from "react";
import "./MissionControlRows.css";

export function Rows({ label, children }: { label?: string; children: ReactNode }) {
  return (
    <ul className="mc-rows" aria-label={label}>
      {children}
    </ul>
  );
}

export function Row({
  icon,
  title,
  detail,
  note,
  end,
  tip,
  current,
  onOpen,
  children,
}: {
  icon: ReactNode;
  title: ReactNode;
  /** Quiet words after the title, on its line. */
  detail?: ReactNode;
  /** Quiet words on lines of their own. */
  note?: ReactNode;
  end?: ReactNode;
  tip?: string;
  /** The row whose content stands beside or under the list. */
  current?: boolean;
  /** Makes the whole row a button. Its title then stays on one line. */
  onOpen?: () => void;
  /** What the row holds, under its title. */
  children?: ReactNode;
}) {
  const content = (
    <>
      <span className="mc-row-icon">{icon}</span>
      <div className="mc-row-title">
        {title}
        {detail && (
          <>
            {/* A space, not a margin: at the end of a line it takes no room on the next one. */}
            <span className="mc-row-gap"> </span>
            <span className="mc-row-detail">{detail}</span>
          </>
        )}
      </div>
      {end && <span className="mc-row-end">{end}</span>}
      {(note || children) && (
        <div className="mc-row-body">
          {note && <div className="mc-row-note">{note}</div>}
          {children}
        </div>
      )}
    </>
  );
  return (
    <li>
      {onOpen ? (
        <button type="button" className="mc-row" data-tip={tip} aria-current={current || undefined} onClick={onOpen}>
          {content}
        </button>
      ) : (
        <div className="mc-row">{content}</div>
      )}
    </li>
  );
}

/** The row on top of a tab: what the tab holds, and what can be done with all of it. */
export function TabToolbar({ summary, children }: { summary: ReactNode; children?: ReactNode }) {
  return (
    <div className="mc-tab-toolbar">
      <span>{summary}</span>
      {children}
    </div>
  );
}

/** A tab, or a list in it, with nothing to show. */
export function Nothing({ children }: { children: ReactNode }) {
  return <p className="mc-nothing">{children}</p>;
}
