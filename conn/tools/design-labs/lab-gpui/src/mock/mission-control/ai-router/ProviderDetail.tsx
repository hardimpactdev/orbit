// A provider: its accounts, what is left of each, and whether the router uses them.
import { useEffect, useState, type ReactNode } from "react";
import {
  Card,
  Cards,
  Detail,
  DetailNotice,
  PanelBarGroup,
  Property,
  PropertyList,
  Status,
  Switch,
  Table,
  usePrompt,
  type PageProps,
} from "../shared";
import { Ahead } from "../recording/Ahead";
import { PeriodFilter, useLinks, useRowState, type Fleet } from "../recording/fleet";
import { accountOutlooks } from "../recording/outlook";
import { tokensOf } from "../recording/provider";
import { Recording } from "../recording/Recording";
import type { Account, Provider } from "./fixture";
import { PACE_LEGEND, paced, pooled, QuotaBars, QuotaResets, remainingText, resetText } from "./quota";

/** What the last reading of an account gave. */
const collected = (account: Account) =>
  account.error ?? (account.disabled ? "Disabled" : account.windows.length ? "Cached" : "No quota reported");

const AccountState = ({ account }: { account: Account }) =>
  account.disabled ? (
    <Status>Disabled</Status>
  ) : account.error ? (
    <Status state="failed">Error</Status>
  ) : (
    <Status>OK</Status>
  );

export function ProviderDetail({
  provider,
  updated,
  refresh,
  fails,
  onSwitch,
  fleet,
  open,
  onBack,
}: {
  provider: Provider;
  updated: string;
  /** The button that reads the quotas again. */
  refresh: ReactNode;
  /** The router refuses to switch an account. */
  fails: boolean;
  onSwitch: (id: string, disabled: boolean) => void;
  fleet: Fleet;
  open: PageProps["open"];
  onBack: () => void;
}) {
  const said = usePrompt();
  const [switching, setSwitching] = useState<Account>();
  const [refused, setRefused] = useState(false);
  // The router answers after a moment; until then no other account can be switched
  useEffect(() => {
    if (!switching) return;
    const timer = setTimeout(() => {
      setSwitching(undefined);
      if (fails) return setRefused(true);
      onSwitch(switching.id, !switching.disabled);
      said.tell(`${switching.disabled ? "Enabled" : "Disabled"} account ${switching.label}.`);
    }, 600);
    return () => clearTimeout(timer);
  }, [switching]);
  const windows = pooled(provider.accounts);
  const tokens = tokensOf(fleet.history, provider.id);
  const ahead = fleet.state === "new" ? [] : accountOutlooks(provider.accounts, !!fleet.scene.calm);
  const opening = useRowState(fleet, "tokens", "Tokens");
  const links = useLinks((account: Account) => `account:${account.id}`);
  return (
    <Detail
      list="AI router"
      current={provider.name}
      onBack={onBack}
      title={provider.name}
      actions={
        <>
          {tokens && (
            <PanelBarGroup>
              <PeriodFilter />
            </PanelBarGroup>
          )}
          <PanelBarGroup>{refresh}</PanelBarGroup>
        </>
      }
      rows={
        (tokens || ahead.length > 0) && (
          <>
            {tokens && <Recording history={fleet.history} tracks={[tokens]} open={open} {...opening} />}
            {!opening.waiting && ahead.length > 0 && (
              <Ahead providers={ahead} open={open} label={ahead.length > 1 ? "Fullest account" : "Account limit"} kind="account" to={null} pointed={links.pointed} onPoint={links.rows.onPoint} />
            )}
          </>
        )
      }
      notices={
        refused ? (
          <DetailNotice tone="error" lead="Account not switched">
            The router did not answer. Try again.
          </DetailNotice>
        ) : (
          said.view
        )
      }
      properties={
        <PropertyList>
          <Property icon="clock" label="Cache updated">
            {updated}
          </Property>
          <Property icon="usage" label="Windows">
            {windows.map(remainingText).join(" · ") || "No quota reported"}
          </Property>
        </PropertyList>
      }
    >
      <div className="mcx-ai-router-parts">
        <Cards>
          <Card title="Accounts" count={provider.accounts.length}>
            <Table
              label="Accounts"
              {...links.list}
              rows={provider.accounts}
              rowId={(account) => account.id}
              empty="No accounts in this pool."
              detail={(account) => (
                <>
                  {account.error && <span className="mcx-ai-router-error">{account.error} · </span>}
                  {[
                    account.windows.length && `Resets in ${account.windows.map(resetText).join(", ")}`,
                    account.label,
                    !account.error && collected(account),
                  ]
                    .filter(Boolean)
                    .join(" · ")}
                </>
              )}
              columns={[
                { key: "account", label: "Account", flex: true, cell: (account) => account.id },
                { key: "label", label: "Label", flex: true, cell: (account) => account.label, muted: true, from: 880 },
                { key: "state", label: "State", cell: (account) => <AccountState account={account} />, from: 400 },
                {
                  key: "quota",
                  label: "Quota remaining",
                  flex: true,
                  cell: (account) => <QuotaBars windows={paced(account.windows)} />,
                },
                {
                  key: "resets",
                  label: "Resets in",
                  cell: (account) => <QuotaResets windows={account.windows} />,
                  muted: true,
                  from: 640,
                },
                { key: "collection", label: "Collection", cell: collected, muted: true, from: 880 },
                {
                  key: "control",
                  label: "Enabled",
                  align: "end",
                  cell: (account) => (
                    <span className="mcx-ai-router-switch">
                      <Switch
                        label={`Use ${account.id}`}
                        checked={switching?.id === account.id ? account.disabled : !account.disabled}
                        disabled={!!switching}
                        onChange={() => {
                          setRefused(false);
                          setSwitching(account);
                        }}
                      />
                    </span>
                  ),
                },
              ]}
            />
          </Card>
          <p className="mcx-ai-router-foot">{PACE_LEGEND}</p>
        </Cards>
      </div>
    </Detail>
  );
}
