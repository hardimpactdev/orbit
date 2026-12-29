// One rule: what it is, how the node compares, and switching or removing it.
import {
  Copy,
  Detail,
  DetailNotice,
  Menu,
  PanelBarButton,
  PanelBarGroup,
  Property,
  PropertyLink,
  PropertyList,
  Status,
  useConfirm,
  usePrompt,
  type PageProps,
} from "../shared";
import { useState, type ReactNode } from "react";
import { addRule, identity, later, portOf, removeRule, ruleNode, ruleState, ruleTitle, type FirewallRule } from "./fixture";
import { useActionsFail } from "./RuleDialog";

/** A switch that took the old rule away and could not add the new one. */
export interface FailedSwitch {
  readonly rule: FirewallRule;
  readonly action: FirewallRule["action"];
}

const LIVE = {
  drift: "The node's rule differs from this one.",
  missing: "The node does not have this rule.",
  "no report": "The node has not reported this rule.",
} as const;

export function RulePage({
  rule,
  open,
  onFailedSwitch,
}: Pick<PageProps, "open"> & { rule: FirewallRule; onFailedSwitch: (failed: FailedSwitch) => void }) {
  const confirm = useConfirm();
  const prompt = usePrompt();
  const [step, setStep] = useState("");
  const [error, setError] = useState("");
  const fails = useActionsFail();
  const node = ruleNode(rule);
  const other = rule.action === "allow" ? "deny" : "allow";
  // The Hub knows a rule by its port, protocol and source, so the old one goes before the new one comes.
  function switchAction() {
    setError("");
    setStep("Removing the existing rule…");
    later(() => {
      setStep(`Adding the ${other} rule…`);
      later(() => {
        setStep("");
        if (fails) {
          removeRule(rule.id);
          onFailedSwitch({ rule, action: other });
          return open({});
        }
        const { id: _, status: __, match: ___, failedStep: ____, errorCode: _____, ...same } = rule;
        open({ item: addRule({ ...same, action: other }) });
        prompt.tell(`Switched ${identity(rule)} to ${other} on ${node}.`);
      });
    });
  }
  const remove = () =>
    confirm.ask({
      title: "Remove firewall rule",
      body: `Remove ${identity(rule)} on ${node}?`,
      confirm: "Remove rule",
      destructive: true,
      run: () => {
        if (fails) return setError("The node did not answer, so the rule is still there (ssh.unreachable).");
        removeRule(rule.id);
        open({});
      },
    });
  const { label, state } = ruleState({ status: rule.status, match: "exact" });
  const value = (words: ReactNode, copy?: string) => (
    <>
      <span className="mcx-firewall-value">{words}</span>
      {copy && <Copy value={copy} label="Copy" />}
    </>
  );
  return (
    <Detail
      list="Firewall"
      current={rule.label ?? identity(rule)}
      onBack={() => open({})}
      title={ruleTitle(rule)}
      actions={
        <PanelBarGroup>
          <Menu
            label="Rule actions"
            entries={[
              {
                label: `Switch to ${other}`,
                icon: other === "allow" ? "shield-check" : "shield-off",
                disabled: !!step,
                run: switchAction,
              },
              "separator",
              { label: "Remove rule", icon: "delete", danger: true, disabled: !!step, run: remove },
            ]}
          >
            {(opener) => <PanelBarButton icon="more-horizontal" label="Rule actions" {...opener} />}
          </Menu>
        </PanelBarGroup>
      }
      notices={
        <>
          {error && (
            <DetailNotice tone="error" lead="Not removed.">
              {error}
            </DetailNotice>
          )}
          {step && (
            <p className="mc-detail-notice" role="status">
              <Status state="running">{step}</Status>
            </p>
          )}
          {prompt.view}
        </>
      }
      properties={
        <PropertyList>
          {rule.label && (
            <Property icon="tag" label="Label">
              {value(rule.label, rule.label)}
            </Property>
          )}
          <Property icon="plug" label="Port">
            {value(rule.port, rule.port)}
          </Property>
          <Property icon="layers" label="Protocol">
            {rule.protocol}
          </Property>
          <Property icon={rule.action === "allow" ? "shield-check" : "shield-off"} label="Action">
            {rule.action === "allow" ? "Allow" : "Deny"}
          </Property>
          <Property icon="globe" label="Source">
            {value(rule.source, rule.source)}
          </Property>
          <Property icon="circle" label="Status">
            <Status {...(state && { state })}>{label}</Status>
          </Property>
          <Property icon="server" label="Node">
            <PropertyLink onClick={() => open({ view: "nodes", item: rule.nodeId, section: "firewall" })}>{node}</PropertyLink>
          </Property>
          {rule.interface && (
            <Property icon="route" label="Interface">
              {rule.interface}
            </Property>
          )}
          {rule.match !== "exact" && (
            <Property icon="activity" label="Live state">
              <span className="mcx-firewall-live" data-tip={LIVE[rule.match]}>
                <Status state="attention">
                  {ruleState({ status: "active", match: rule.match }).label}
                </Status>
              </span>
            </Property>
          )}
          {rule.failedStep && (
            <Property icon="workflow" label="Failed step">
              <span className="mc-alarm">{rule.failedStep}</span>
            </Property>
          )}
          {rule.errorCode && (
            <Property icon="code" label="Error code">
              <span className="mc-alarm mcx-firewall-value">{rule.errorCode}</span>
              <Copy value={rule.errorCode} label="Copy" />
            </Property>
          )}
        </PropertyList>
      }
    >
      {confirm.view}
    </Detail>
  );
}

/** Stays over the list until the rule is there again, or is let go. */
export function SwitchIncomplete({ failed, onChange }: { failed: FailedSwitch; onChange: (next: FailedSwitch | null) => void }) {
  const [busy, setBusy] = useState(false);
  const fails = useActionsFail();
  const { rule, action } = failed;
  function retry() {
    setBusy(true);
    later(() => {
      setBusy(false);
      if (fails) return;
      const { id: _, status: __, match: ___, failedStep: ____, errorCode: _____, ...same } = rule;
      addRule({ ...same, action });
      onChange(null);
    });
  }
  return (
    <div className="mcx-firewall-incomplete" role="alert">
      <p>
        <strong>Switch to {action} incomplete.</strong> The existing rule was removed, but adding the {action} rule failed
        (firewall.apply_failed). {portOf(rule)} from {rule.source} on {ruleNode(rule)} is not in the firewall now.
      </p>
      <PanelBarGroup>
        <PanelBarButton label="Retry add" disabled={busy} onClick={retry}>
          {busy ? "Retrying…" : "Retry add"}
        </PanelBarButton>
        <PanelBarButton icon="close" label="Dismiss" disabled={busy} onClick={() => onChange(null)} />
      </PanelBarGroup>
    </div>
  );
}
