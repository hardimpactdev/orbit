// A node's page: what is wrong with it, its actions, and the tabs Overview, Tools and, on Linux, Firewall.
import { useState } from "react";
import {
  Detail,
  DetailNotice,
  Menu,
  Missing,
  PanelBarButton,
  PanelBarGroup,
  useLabChoice,
  usePrompt,
  type PageProps,
} from "../shared";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import { later } from "../firewall/fixture";
import { useActionsFail } from "../firewall/RuleDialog";
import { inState, NODE_RECORDS, NODE_STATES, nodeStatus, type NodeRecord } from "./fixture";
import { NodeFirewall } from "./NodeFirewall";
import { NodeOverview, type NodeOperation } from "./NodeOverview";
import { NodeTools, type Result } from "./NodeTools";
import { nextOperation } from "./tools";

/** What stands under the name: a problem first, in the words of the Hub. */
function Notice({ node, refreshFailed }: { node: NodeRecord; refreshFailed: boolean }) {
  if (refreshFailed)
    return (
      <DetailNotice tone="question" lead="Not refreshed.">
        The status of this node could not be read. These are the last known values.
      </DetailNotice>
    );
  const { label, state } = nodeStatus(node);
  if (node.failure)
    return (
      <DetailNotice tone="error" lead="Setup failed">
        at {node.failure.step} ({node.failure.code}).
      </DetailNotice>
    );
  if (!node.reason) return null;
  return (
    <DetailNotice tone={state === "failed" ? "error" : "question"} lead={`${label}.`}>
      {node.reason}
    </DetailNotice>
  );
}

export function NodeDetail({ item, section, open }: PageProps) {
  const record = NODE_RECORDS.use().find(({ id }) => id === item);
  const state = useLabChoice("Mission Control", "node", "Node", [...NODE_STATES, "refresh failed"]);
  const fails = useActionsFail();
  const prompt = usePrompt();
  const [problem, setProblem] = useState<Extract<Result, { ok: false }> | null>(null);
  const [checking, setChecking] = useState(false);
  const [report, setReport] = useState(false);
  const [started, setStarted] = useState<readonly NodeOperation[]>([]);
  if (!record)
    return (
      <Missing list="Nodes" current={item} onBack={() => open({})}>
        This node is gone.
      </Missing>
    );
  const node = state === "refresh failed" ? record : inState(record, state);
  function say(result: Result | null) {
    setProblem(result && !result.ok ? result : null);
    if (result?.ok) prompt.tell(result.text);
  }
  function check() {
    setChecking(true);
    setReport(false);
    setProblem(null);
    later(() => {
      setChecking(false);
      if (fails) return setProblem({ ok: false, lead: "Doctor failed.", text: "The Hub did not answer in 10 seconds." });
      setReport(true);
      if (section) open({ item });
    });
  }
  function converge() {
    if (fails) return say({ ok: false, lead: "Not started.", text: `Another operation holds ${node.name} (operation.node_busy).` });
    setStarted([{ id: nextOperation(), kind: "node.converge", status: "Running", step: "plan", started: "just now", here: true }, ...started]);
    say({ ok: true, text: `Started converge on ${node.name}.` });
  }
  const command = `orbit node:ssh ${node.name}`;
  const firewall = node.platform === "linux";
  return (
    <Detail
      list="Nodes"
      current={node.name}
      onBack={() => open({})}
      title={node.name}
      actions={
        <PanelBarGroup>
          <Menu
            label="Node actions"
            entries={[
              { label: "Run doctor", icon: "diagnostics", disabled: checking, run: check },
              {
                label: "Copy SSH command",
                icon: "terminal",
                run: async () => {
                  if (await copyFeedText(command)) say({ ok: true, text: `Copied ${command}. Run it in a terminal.` });
                },
              },
              "separator",
              { label: "Converge", icon: "refresh", run: converge },
            ]}
          >
            {(opener) => <PanelBarButton icon="more-horizontal" label="Node actions" {...opener} />}
          </Menu>
        </PanelBarGroup>
      }
      notices={
        <>
          <Notice node={node} refreshFailed={state === "refresh failed"} />
          {problem && (
            <DetailNotice tone="error" lead={problem.lead}>
              {problem.text}
            </DetailNotice>
          )}
          {prompt.view}
        </>
      }
      tabs={[{ id: "overview", label: "Overview" }, { id: "tools", label: "Tools" }, ...(firewall ? [{ id: "firewall", label: "Firewall" }] : [])]}
      section={section === "firewall" && !firewall ? "" : section}
      onSection={(next) => open({ item, section: next === "overview" ? "" : next })}
    >
      {section === "tools" ? (
        <NodeTools node={node} say={say} />
      ) : section === "firewall" && firewall ? (
        <NodeFirewall node={node} say={say} open={open} />
      ) : (
        <NodeOverview
          node={node}
          started={started}
          report={report}
          checking={checking}
          onCheck={check}
          onDismiss={() => setReport(false)}
          open={open}
        />
      )}
    </Detail>
  );
}
