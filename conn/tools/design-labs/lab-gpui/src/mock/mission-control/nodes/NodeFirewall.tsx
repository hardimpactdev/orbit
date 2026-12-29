// A node's Firewall tab: the operators' rules, Orbit's own and what else the node reports, against each other.
import { useState } from "react";
import {
  Card,
  Cards,
  InlineIconButton,
  Loading,
  PanelBar,
  PanelBarButton,
  PanelBarGroup,
  PanelBarSpacer,
  PanelBarText,
  Status,
  Table,
  useConfirm,
  useLabChoice,
  type PageProps,
  type StateName,
} from "../shared";
import { identity, later, portOf, removeRule, RULES, ruleState, type FirewallRule } from "../firewall/fixture";
import { RuleDialog, useActionsFail } from "../firewall/RuleDialog";
import { ORBIT_RULES, UNKNOWN_RULES, type NodeRecord } from "./fixture";
import type { Result } from "./NodeTools";

/** A rule of any origin. Only an operator's leads somewhere and can be removed. */
interface Line {
  readonly id: string;
  readonly name: string;
  readonly port: string;
  readonly action: string;
  readonly source: string;
  readonly label: string;
  readonly state?: StateName;
  readonly missing: boolean;
  readonly rule?: FirewallRule;
}

export function NodeFirewall({ node, say, open }: { node: NodeRecord; say: (result: Result | null) => void } & Pick<PageProps, "open">) {
  const all = RULES.use();
  const state = useLabChoice("Mission Control", "nodeFirewall", "Node firewall", ["ready", "loading", "outdated", "refresh failed", "not read", "inactive", "empty"]);
  const fails = useActionsFail();
  const confirm = useConfirm();
  const [adding, setAdding] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  if (state === "loading") return <Loading label="Loading firewall…" />;

  // Without a reading of the node there are only the rules on record
  const live = state !== "not read" && state !== "inactive" && state !== "empty";
  const rules = state === "empty" ? [] : all.filter((rule) => rule.nodeId === node.id);
  const lines: Line[] = [
    ...rules.map((rule) => ({
      id: rule.id,
      name: rule.label ?? identity(rule),
      port: portOf(rule),
      action: rule.action,
      source: rule.source,
      ...ruleState(live ? rule : { ...rule, match: "exact" }),
      missing: live && rule.match === "missing" && rule.status !== "failed",
      rule,
    })),
    ...(state === "not read" || state === "empty" ? [] : (ORBIT_RULES[node.id] ?? [])).map((rule) => ({
      id: rule.name,
      ...rule,
      port: portOf(rule),
      ...(live && rule.match !== "exact" ? ruleState({ status: "active", match: rule.match }) : { label: "Locked" }),
      missing: live && rule.match === "missing",
    })),
    ...(live ? (UNKNOWN_RULES[node.id] ?? []) : []).map((rule) => ({
      id: `unknown-${rule.name}`,
      ...rule,
      port: portOf(rule),
      ...ruleState({ status: "active", match: "drift" }),
      missing: false,
    })),
  ];
  const missing = lines.filter((line) => line.missing);
  const drift = lines.filter((line) => line.label === "Drift").length;
  const remove = (rule: FirewallRule) =>
    confirm.ask({
      title: "Remove firewall rule",
      body: `Remove ${identity(rule)} on ${node.name}?`,
      confirm: "Remove rule",
      destructive: true,
      run: () => {
        if (fails) return say({ ok: false, lead: "Not removed.", text: "The node did not answer, so the rule is still there (ssh.unreachable)." });
        removeRule(rule.id);
        say({ ok: true, text: `Removed ${identity(rule)}.` });
      },
    });
  const table = (label: string, rows: readonly Line[]) => (
    <Table
      label={label}
      rows={rows}
      rowId={(line) => line.id}
      onOpen={(line) => line.rule && open({ view: "firewall", item: line.rule.id })}
      detail={(line) => `${line.port} · ${line.action === "allow" ? "Allow" : "Deny"} ${line.source}`}
      empty={state === "inactive" ? "Live UFW is inactive." : "No firewall rules."}
      columns={[
        { key: "name", label: "Name", flex: true, cell: (line) => line.name, sort: (line) => line.name },
        { key: "port", label: "Port", from: 400, width: "116px", cell: (line) => line.port, sort: (line) => Number.parseInt(line.port) || 0 },
        { key: "action", label: "Action", from: 480, width: "80px", cell: (line) => (line.action === "allow" ? "Allow" : "Deny"), sort: (line) => line.action },
        { key: "source", label: "Source", from: 560, flex: true, muted: true, cell: (line) => line.source, sort: (line) => line.source },
        {
          key: "status",
          label: "Status",
          width: "100px",
          cell: (line) => (
            <span data-tip={line.label === "Locked" ? "Orbit's own rule: it cannot be removed" : undefined}>
              <Status {...(line.state && { state: line.state })}>{line.label}</Status>
            </span>
          ),
          sort: (line) => line.label,
        },
        {
          key: "actions",
          label: "",
          align: "end",
          width: "40px",
          cell: ({ rule, name }) => rule && <InlineIconButton icon="delete" label={`Remove ${name}`} onClick={() => remove(rule)} />,
        },
      ]}
    />
  );
  return (
    <section aria-label="Firewall">
      <PanelBar line label="Firewall toolbar">
        <PanelBarText className="mcx-nodes-scan" role="status">
          {refreshing ? (
            <Status state="running">Reading the live rules…</Status>
          ) : state === "not read" ? (
            "Rules on record only"
          ) : (
            <>
              UFW {state === "inactive" ? "inactive" : "active"}
              <span className="mcx-nodes-when"> · observed {state === "outdated" || state === "refresh failed" ? "2h ago" : "12s ago"}</span>
              {drift > 0 && <span data-warn=""> · {drift} drift</span>}
              {missing.length > 0 && <span data-warn=""> · {missing.length} missing</span>}
            </>
          )}
        </PanelBarText>
        <PanelBarSpacer />
        <PanelBarGroup>
          <PanelBarButton icon="add" label="Add rule" onClick={() => setAdding(true)}>
            Add rule
          </PanelBarButton>
          <PanelBarButton
            icon="refresh"
            label="Refresh"
            disabled={refreshing}
            onClick={() => {
              setRefreshing(true);
              later(() => setRefreshing(false), 1200);
            }}
          />
        </PanelBarGroup>
      </PanelBar>
      {state === "outdated" && (
        <p className="mcx-nodes-note">
          <strong>Possibly outdated.</strong> The node agent has not reported recently, so the live rules may differ by now.
        </p>
      )}
      {(state === "refresh failed" || state === "not read") && (
        <p className="mcx-nodes-note">
          <strong>{state === "not read" ? "Live rules not read." : "Live rules not refreshed."}</strong> The node did not answer in time.{" "}
          {state === "not read" ? "These are the operators' rules on record." : "These are the rules it reported last."}
        </p>
      )}
      <Cards>
        <Card label="Firewall">
          <div className="mcx-nodes-even">{table("Firewall", lines.filter((line) => !line.missing))}</div>
        </Card>
        {missing.length > 0 && (
          <Card title="Missing from live" count={missing.length}>
            <div className="mcx-nodes-even">{table("Missing from live", missing)}</div>
          </Card>
        )}
      </Cards>
      {adding && <RuleDialog nodeId={node.id} onAdded={(text) => say({ ok: true, text })} onClose={() => setAdding(false)} />}
      {confirm.view}
    </section>
  );
}
