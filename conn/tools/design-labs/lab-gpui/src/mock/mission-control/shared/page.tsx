// A list page: its bar (search, filters, actions) over what scrolls. With rows on top the page's name and period have a
// bar of their own, and the other one goes with the list, right over what it searches.
import { Children, Fragment, isValidElement, type ReactNode } from "react";
import { Menu } from "../../Menu";
import { ConnectionStatus } from "../../MissionControlConnection";
import { PanelBar, PanelBarDivider, PanelBarFilter, PanelBarGroup, PanelBarSearch, PanelBarSpacer, PanelBarText } from "../../PanelBar";
import "./shared.css";

/** A fragment's parts count one by one. */
export const parts = (children: ReactNode): ReactNode[] =>
  Children.toArray(children).flatMap((child) =>
    isValidElement<{ children?: ReactNode }>(child) && child.type === Fragment ? parts(child.props.children) : [child],
  );

export function Page({
  label,
  search = "",
  onSearch,
  searchLabel = `Search ${label.toLowerCase()}`,
  filters,
  actions,
  title,
  line = true,
  rows,
  period,
  tools,
  children,
}: {
  /** The page's name: a heading that is read, not drawn. */
  label: string;
  /** What stands where the search would, in a bar that has filters or actions but no search: the name, drawn. */
  title?: ReactNode;
  search?: string;
  /** Gives the bar a search. */
  onSearch?: (value: string) => void;
  searchLabel?: string;
  /** `Filter`s; they share one container, with a line between two. */
  filters?: ReactNode;
  /** `PanelBarButton`s; they share one container. */
  actions?: ReactNode;
  /** A line under the bar. Without it a table's headings stand in one surface with the bar. */
  line?: boolean;
  /** The rows of the recording that the page opens with. */
  rows?: ReactNode;
  /** The rows' period, at the end of the page's bar. */
  period?: ReactNode;
  /** With rows: a bar of the list's own, in place of search, filters and actions. */
  tools?: ReactNode;
  children: ReactNode;
}) {
  if (rows)
    return (
      <section className="mcx" aria-label={label}>
        <h2 className="mcx-sr">{label}</h2>
        <PanelBar line label={`${label} period`} className="mcx-page-bar">
          <PanelBarText className="mcx-bar-title">
            <span aria-hidden="true">{label}</span>
          </PanelBarText>
          <PanelBarSpacer />
          <PanelBarGroup>{period}</PanelBarGroup>
          <span className="mcx-bar-connection">
            <ConnectionStatus />
          </span>
        </PanelBar>
        <div className="mcx-body mcx-body-rows">
          {rows}
          <div className="mcx-list-bar">
            {tools ?? (
              <PanelBar line={line} label={`${label} toolbar`}>
                {onSearch ? <PanelBarSearch label={searchLabel} value={search} onChange={onSearch} clearable /> : <PanelBarSpacer />}
                <Controls filters={filters} actions={actions} />
              </PanelBar>
            )}
          </div>
          {children}
        </div>
      </section>
    );
  return (
    <section className="mcx" aria-label={label}>
      <h2 className="mcx-sr">{label}</h2>
      {!(onSearch || filters || actions) ? (
        // Nothing to press: the page's name, so that it starts where every page does. Narrow, the shell's bar says it.
        <PanelBar line={line} label={`${label} toolbar`} className="mcx-title-bar">
          <PanelBarText aria-hidden="true">{label}</PanelBarText>
          <PanelBarSpacer />
          <span className="mcx-bar-connection">
            <ConnectionStatus />
          </span>
        </PanelBar>
      ) : (
        <PanelBar line={line} label={`${label} toolbar`}>
          {onSearch ? (
            <PanelBarSearch label={searchLabel} value={search} onChange={onSearch} clearable />
          ) : (
            <>
              {title && <PanelBarText className="mcx-bar-title">{title}</PanelBarText>}
              <PanelBarSpacer />
            </>
          )}
          <Controls filters={filters} actions={actions} />
          <span className="mcx-bar-connection">
            <ConnectionStatus />
          </span>
        </PanelBar>
      )}
      <div className="mcx-body">{children}</div>
    </section>
  );
}

const Controls = ({ filters, actions }: { filters: ReactNode; actions: ReactNode }) => (
  <>
    {filters && (
      <PanelBarGroup>
        {parts(filters).map((filter, index) => (
          <Fragment key={index}>
            {index > 0 && <PanelBarDivider />}
            {filter}
          </Fragment>
        ))}
      </PanelBarGroup>
    )}
    {actions && <PanelBarGroup>{actions}</PanelBarGroup>}
  </>
);

/** One choice in a page's bar. An empty value is all of them. In a narrow bar only the icon stays. */
export function Filter({
  label,
  value,
  options,
  onChange,
  icon = "filter",
  all = "All",
  find,
  counts,
}: {
  label: string;
  value: string;
  options: readonly string[];
  onChange: (value: string) => void;
  icon?: string;
  all?: string;
  /** Puts a search over a long list of options, with this placeholder. */
  find?: string;
  /** How many each option has, at its row's end. */
  counts?: Readonly<Record<string, number>>;
}) {
  return (
    <Menu
      label={label}
      {...(find && { find })}
      entries={[
        { label: all, checked: !value, run: () => onChange("") },
        ...options.map((option) => ({
          label: option,
          checked: option === value,
          run: () => onChange(option),
          ...(counts && { hint: String(counts[option] ?? 0) }),
        })),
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
