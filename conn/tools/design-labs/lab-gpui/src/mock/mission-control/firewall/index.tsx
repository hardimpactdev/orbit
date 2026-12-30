// The Firewall page: every rule in the fleet, and one rule's own page.
import { useState } from "react";
import {
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  Page,
  PanelBarButton,
  StateIcon,
  Status,
  Table,
  useLabChoice,
  type PageProps,
} from "../shared";
import { FIREWALL_NODES, RULES, identity, portOf, ruleNode, ruleState, type FirewallRule, type RuleAction } from "./fixture";
import { RuleDialog } from "./RuleDialog";
import { RulePage, SwitchIncomplete, type FailedSwitch } from "./RulePage";
import "./firewall.css";

const ACTION = { allow: "Allow", deny: "Deny" } as const;

const matches = (rule: FirewallRule, search: string) =>
  [ruleNode(rule), portOf(rule), rule.action, rule.source, ruleState(rule).label, rule.label, rule.interface, rule.errorCode]
    .join(" ")
    .toLowerCase()
    .includes(search.trim().toLowerCase());

export default function FirewallPage({ item, open }: PageProps) {
  const rules = RULES.use();
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [adding, setAdding] = useState<RuleAction | null>(null);
  const [added, setAdded] = useState("");
  const [failed, setFailed] = useState<FailedSwitch | null>(null);
  const state = useLabChoice("Mission Control", "firewallState", "Firewall", ["ready", "loading", "error", "empty"]);

  if (item) {
    const rule = rules.find(({ id }) => id === item);
    // The key is the rule without its action, so a switched rule's page stays and says what happened
    return rule ? (
      <RulePage key={`${rule.nodeId} ${identity(rule)}`} rule={rule} open={open} onFailedSwitch={setFailed} />
    ) : (
      <Missing list="Firewall" current={item} onBack={() => open({})}>
        This rule is gone.
      </Missing>
    );
  }
  const shown = state === "empty" ? [] : rules.filter((rule) => (!node || ruleNode(rule) === node) && matches(rule, search));
  return (
    <Page
      label="Firewall"
      line={false}
      search={search}
      onSearch={setSearch}
      searchLabel="Search rules"
      filters={<Filter label="Node" icon="server" value={node} options={FIREWALL_NODES.map(({ name }) => name)} onChange={setNode} />}
      actions={
        <>
          <PanelBarButton icon="shield-check" label="Allow" className="mcx-firewall-add" data-tip="Allow traffic" onClick={() => setAdding("allow")}>
            <span className="mcx-firewall-word">Allow</span>
          </PanelBarButton>
          <PanelBarButton icon="shield-off" label="Deny" className="mcx-firewall-add" data-tip="Deny traffic" onClick={() => setAdding("deny")}>
            <span className="mcx-firewall-word">Deny</span>
          </PanelBarButton>
        </>
      }
    >
      {failed && <SwitchIncomplete failed={failed} onChange={setFailed} />}
      {added && (
        <p className="mcx-firewall-added" role="status">
          <StateIcon state="passed" />
          <span>{added}</span>
        </p>
      )}
      {state === "loading" ? (
        <Loading />
      ) : state === "error" ? (
        <Failed title="Rules not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : state === "empty" ? (
        <EmptyState icon="shield" title="No rules">
          Allow or deny traffic to add the first one.
        </EmptyState>
      ) : (
        <div className="mcx-list mcx-firewall-list">
          <Table
            label="Firewall"
            roomy
            rows={shown}
            rowId={(rule) => rule.id}
            onOpen={(rule) => open({ item: rule.id })}
            detail={(rule) => [`${ACTION[rule.action]} ${rule.source}`, rule.label].filter(Boolean).join(" · ")}
            empty="No rule matches."
            columns={[
              { key: "node", label: "Node", cell: ruleNode, sort: ruleNode, flex: true },
              { key: "port", label: "Port", cell: portOf, sort: (rule) => Number.parseInt(rule.port) || 0, flex: true },
              { key: "action", label: "Action", cell: (rule) => ACTION[rule.action], sort: (rule) => rule.action, from: 560, flex: true },
              { key: "source", label: "Source", cell: (rule) => rule.source, sort: (rule) => rule.source, from: 560, muted: true, flex: true },
              {
                key: "status",
                label: "Status",
                cell: (rule) => {
                  const { label, state } = ruleState(rule);
                  return <Status {...(state && { state })}>{label}</Status>;
                },
                sort: (rule) => ruleState(rule).label,
              },
            ]}
          />
        </div>
      )}
      {adding && (
        <RuleDialog
          action={adding}
          startNode={FIREWALL_NODES.find(({ name }) => name === node)?.id ?? FIREWALL_NODES[0]!.id}
          onAdded={setAdded}
          onClose={() => setAdding(null)}
        />
      )}
    </Page>
  );
}
