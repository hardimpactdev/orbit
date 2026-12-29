// A list page: its bar (search, filters, actions) over what scrolls.
import { Children, Fragment, type ReactNode } from "react";
import { Menu } from "../../Menu";
import { ConnectionStatus } from "../../MissionControlConnection";
import { PanelBar, PanelBarDivider, PanelBarFilter, PanelBarGroup, PanelBarSearch, PanelBarSpacer } from "../../PanelBar";
import "./shared.css";

export function Page({
  label,
  search = "",
  onSearch,
  searchLabel = `Search ${label.toLowerCase()}`,
  filters,
  actions,
  children,
}: {
  /** The page's name: a heading that is read, not drawn. */
  label: string;
  search?: string;
  /** Gives the bar a search. */
  onSearch?: (value: string) => void;
  searchLabel?: string;
  /** `Filter`s; they share one container, with a line between two. */
  filters?: ReactNode;
  /** `PanelBarButton`s; they share one container. */
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="mcx" aria-label={label}>
      <h2 className="mcx-sr">{label}</h2>
      {(onSearch || filters || actions) && (
        <PanelBar line label={`${label} toolbar`}>
          {onSearch ? (
            <PanelBarSearch label={searchLabel} value={search} onChange={onSearch} clearable />
          ) : (
            <PanelBarSpacer />
          )}
          {filters && (
            <PanelBarGroup>
              {Children.toArray(filters).map((filter, index) => (
                <Fragment key={index}>
                  {index > 0 && <PanelBarDivider />}
                  {filter}
                </Fragment>
              ))}
            </PanelBarGroup>
          )}
          {actions && <PanelBarGroup>{actions}</PanelBarGroup>}
          <span className="mcx-bar-connection">
            <ConnectionStatus />
          </span>
        </PanelBar>
      )}
      <div className="mcx-body">{children}</div>
    </section>
  );
}

/** One choice in a page's bar. An empty value is all of them. In a narrow bar only the icon stays. */
export function Filter({
  label,
  value,
  options,
  onChange,
  icon = "filter",
  all = "All",
}: {
  label: string;
  value: string;
  options: readonly string[];
  onChange: (value: string) => void;
  icon?: string;
  all?: string;
}) {
  return (
    <Menu
      label={label}
      entries={[
        { label: all, checked: !value, run: () => onChange("") },
        ...options.map((option) => ({ label: option, checked: option === value, run: () => onChange(option) })),
      ]}
    >
      {(opener) => (
        <PanelBarFilter icon={icon} name={label} label={value ? `${label}: ${value}` : label} used={!!value} {...opener}>
          <span>{value || label}</span>
        </PanelBarFilter>
      )}
    </Menu>
  );
}
