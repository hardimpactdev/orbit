// Adds a rule: from the fleet's page as Allow or Deny on a node of choice, or from one node's Firewall tab with
// the action as a choice.
import { useState } from "react";
import { Dialog, Field, Select, TextLine, useLabChoice } from "../shared";
import { addRule, FIREWALL_NODES, identity, later, type Protocol, type RuleAction } from "./fixture";
import "./firewall.css";

/** Whether what these pages ask of a node works. */
export const useActionsFail = () =>
  useLabChoice("Mission Control", "nodeActions", "Actions on nodes", ["work", "fail"]) === "fail";

const PORT = /^(any|\d{1,5}(:\d{1,5})?)$/;

export function RuleDialog({
  action: fixedAction,
  nodeId: fixedNode,
  startNode = FIREWALL_NODES[0]!.id,
  onAdded,
  onClose,
}: {
  /** The action, when the button that opened the dialog already said it. */
  action?: RuleAction;
  /** The node, when the dialog opened on its page. */
  nodeId?: string;
  startNode?: string;
  onAdded: (result: string) => void;
  onClose: () => void;
}) {
  const [nodeId, setNodeId] = useState(fixedNode ?? startNode);
  const [port, setPort] = useState("");
  const [protocol, setProtocol] = useState<Protocol>("tcp");
  const [action, setAction] = useState<RuleAction>(fixedAction ?? "allow");
  const [source, setSource] = useState("any");
  const [label, setLabel] = useState("");
  const [portError, setPortError] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const fails = useActionsFail();
  const node = FIREWALL_NODES.find((candidate) => candidate.id === nodeId)?.name ?? nodeId;
  function submit() {
    const rule = { port: port.trim(), protocol, source: source.trim() || "any" };
    if (!PORT.test(rule.port)) return setPortError("Enter a port, such as 443, 8000:8010 or any.");
    setBusy(true);
    setError("");
    later(() => {
      setBusy(false);
      if (fails) return setError("The node refused the rule (firewall.apply_failed).");
      addRule({ ...rule, nodeId, action, ...(label.trim() && { label: label.trim() }) });
      onAdded(`${action === "allow" ? "Allowed" : "Denied"} ${identity(rule)} on ${node}.`);
      onClose();
    });
  }
  return (
    <Dialog
      title={fixedNode ? "Add firewall rule" : fixedAction === "deny" ? "Deny firewall rule" : "Allow firewall rule"}
      confirm={fixedNode ? "Add rule" : fixedAction === "deny" ? "Deny" : "Allow"}
      destructive={fixedAction === "deny"}
      busy={busy}
      error={error || undefined}
      onSubmit={submit}
      onClose={onClose}
    >
      <p className="mcx-firewall-lead">
        {fixedNode
          ? `Allow or restrict traffic on ${node}.`
          : `${fixedAction === "deny" ? "Deny" : "Allow"} inbound traffic matching this port and source.`}
      </p>
      {!fixedNode && (
        <Field label="Node">
          <Select
            label="Node"
            value={node}
            options={FIREWALL_NODES.map(({ name }) => name)}
            onChange={(name) => setNodeId(FIREWALL_NODES.find((candidate) => candidate.name === name)!.id)}
          />
        </Field>
      )}
      <div className="mcx-firewall-pair">
        <Field label="Port" {...(portError && { error: portError })}>
          <TextLine
            aria-label="Port"
            placeholder="443 or 8000:8010"
            value={port}
            disabled={busy}
            onChange={(event) => {
              setPort(event.target.value);
              setPortError("");
            }}
          />
        </Field>
        <Field label="Protocol">
          <Select label="Protocol" value={protocol} options={["tcp", "udp", "any"]} onChange={(value) => setProtocol(value as Protocol)} />
        </Field>
      </div>
      <div className={fixedAction ? undefined : "mcx-firewall-pair"}>
        {!fixedAction && (
          <Field label="Action">
            <Select label="Action" value={action} options={["allow", "deny"]} onChange={(value) => setAction(value as RuleAction)} />
          </Field>
        )}
        <Field label="Source">
          <TextLine
            aria-label="Source"
            placeholder="any or 192.0.2.0/24"
            value={source}
            disabled={busy}
            onChange={(event) => setSource(event.target.value)}
          />
        </Field>
      </div>
      <Field label="Label" hint="Optional short name for the rule.">
        <TextLine aria-label="Label" placeholder="https-public" value={label} disabled={busy} onChange={(event) => setLabel(event.target.value)} />
      </Field>
    </Dialog>
  );
}
