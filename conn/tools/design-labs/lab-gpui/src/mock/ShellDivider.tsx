// The short line in the window's top bar between the headers of two panels. It stands at the end of
// the panel on its left, whose right padding is the gap (`--panel-gap`), so it follows every resize.
import "./ShellDivider.css";

export const ShellDivider = () => <i className="shell-divider" aria-hidden="true" />;
