// Where a detail page is: its list, then the open item. On its own bar on top of the page, or in
// Mission Control's section bar when the panel is narrow.
import { ConnectionStatus } from "./MissionControlConnection";
import "./MissionControlBreadcrumb.css";

export interface Trail {
  /** The list's name, which links back to it. */
  readonly list: string;
  readonly current: string;
  readonly onBack: () => void;
  /** A level between the list and the page: the node whose tools show. */
  readonly via?: { readonly label: string; readonly onOpen: () => void };
}

/** The open section's list: this page's address without the open item. */
function listHref() {
  const url = new URL(location.href);
  for (const key of ["item", "section", "sub", "file"]) url.searchParams.delete(key);
  return url.href;
}

export function BreadcrumbTrail({ list, current, via, onBack }: Trail) {
  return (
    <nav className="mc-trail" aria-label="Breadcrumb">
      <a
        href={listHref()}
        onClick={(event) => {
          // A modified click opens the list elsewhere, as any link does.
          if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
          event.preventDefault();
          onBack();
        }}
      >
        {list}
      </a>
      <span className="mc-trail-separator" aria-hidden="true">
        /
      </span>
      {via && (
        <>
          <button type="button" className="mc-trail-via" onClick={via.onOpen}>
            {via.label}
          </button>
          <span className="mc-trail-separator" aria-hidden="true">
            /
          </span>
        </>
      )}
      <span className="mc-trail-current" aria-current="page">
        {current}
      </span>
    </nav>
  );
}

/** The page's own bar, from 720px of panel width. */
export function MissionControlBreadcrumb(trail: Trail) {
  return (
    <div className="mc-crumbs">
      <BreadcrumbTrail {...trail} />
      <ConnectionStatus />
    </div>
  );
}
