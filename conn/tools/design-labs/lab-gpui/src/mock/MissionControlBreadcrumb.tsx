// The breadcrumb bar of Mission Control's task and pull request pages.
import type { ReactNode } from "react";
import "./MissionControlBreadcrumb.css";

/** The open section's list: this page's address without the open item. */
function listHref() {
  const url = new URL(location.href);
  for (const key of ["item", "section", "file"]) url.searchParams.delete(key);
  return url.href;
}

export function MissionControlBreadcrumb({
  list,
  current,
  beside,
  onBack,
  children,
}: {
  /** The list's name, which links back to it. */
  list: string;
  current: string;
  /** What stands right after the current item, such as the database ID. */
  beside?: ReactNode;
  onBack: () => void;
  /** What stands at the right end of the bar. */
  children?: ReactNode;
}) {
  return (
    <nav className="mc-crumbs" aria-label="Breadcrumb">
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
      <span className="mc-crumbs-separator" aria-hidden="true">
        /
      </span>
      <span className="mc-crumbs-current" aria-current="page">
        {current}
      </span>
      {beside}
      {children}
    </nav>
  );
}
