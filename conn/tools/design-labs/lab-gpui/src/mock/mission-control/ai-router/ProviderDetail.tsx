// A provider: its accounts, how much of their limits is used, and whether the router uses them.
import { Fragment, useEffect, useState, type ReactNode } from "react";
import {
  Card,
  Cards,
  Detail,
  DetailNotice,
  PanelBarGroup,
  Properties,
  Property,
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
import { limitColumns, limitWords, usedText } from "./limits";

/** Whether an account is used, and why its limits are not known. */
const AccountState = ({ account }: { account: Account }) =>
  account.disabled ? (
    <Status>Disabled</Status>
  ) : account.error ? (
    <Status state="failed">{account.error}</Status>
  ) : (
    <Status>{account.windows.length ? "OK" : "No limit reported"}</Status>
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
  /** The button that reads the limits again. */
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
  const tokens = tokensOf(fleet.history, provider.id);
  const ahead = fleet.state === "new" ? [] : accountOutlooks(provider.accounts);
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
      notices={
        refused ? (
          <DetailNotice tone="error" lead="Account not switched">
            The router did not answer. Try again.
          </DetailNotice>
        ) : (
          said.view
        )
      }
    >
      {tokens && <Recording history={fleet.history} tracks={[tokens]} open={open} {...opening} />}
      {ahead.length > 0 && (
        <Ahead waiting={opening.waiting} providers={ahead} open={open} label={ahead.length > 1 ? "Fullest account" : "Account limit"} kind="account" to={null} pointed={links.pointed} onPoint={links.rows.onPoint} />
      )}
      <Cards>
        <Properties>
          <Property icon="clock" label="Limits read">
            {updated}
          </Property>
          <Property icon="usage" label="Used">
            {usedText(provider.accounts) || "No limit reported"}
          </Property>
        </Properties>
        <Card title="Accounts" count={provider.accounts.length}>
          <Table
            label="Accounts"
            {...links.list}
            rows={provider.accounts}
            rowId={(account) => account.id}
            empty="No accounts in this pool."
            detail={(account, out) =>
              [
                out.includes("state") && (account.error || account.disabled || !account.windows.length) && <AccountState account={account} />,
                // An account that is not used has its limits, but they do not count
                ...limitWords([{ ...account, disabled: false }], out),
                out.includes("label") && account.label,
              ]
                .filter(Boolean)
                .map((part, index) => <Fragment key={index}>{index > 0 && " · "}{part}</Fragment>)
            }
            columns={[
              { key: "account", label: "Account", flex: true, cell: (account) => account.id, sort: (account) => account.id },
              { key: "label", label: "Label", flex: true, cell: (account) => account.label, from: 1000 },
              { key: "state", label: "State", width: "152px", cell: (account) => <AccountState account={account} />, from: 720 },
              ...limitColumns<Account>((account) => [{ ...account, disabled: false }]),
              {
                key: "control",
                label: "Enabled",
                align: "end",
                width: "88px",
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
      </Cards>
    </Detail>
  );
}
