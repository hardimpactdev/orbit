// The contract between Mission Control's shell and a page. `README.md` beside this file is the guide.

/** A place in Mission Control. What is left out is empty, except `view`, which is then the current page. */
export interface Place {
  readonly view?: string;
  /** What is open: a node, a route, a project. */
  readonly item?: string;
  /** The open item's tab or subpage. */
  readonly section?: string;
  /** One level further: a node's tool, an instance's deployment. */
  readonly sub?: string;
}

export interface PageProps {
  readonly item: string;
  readonly section: string;
  readonly sub: string;
  /** Goes to a place, as a step that Back undoes. */
  readonly open: (to: Place) => void;
}
