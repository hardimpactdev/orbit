// The Nodes page: the list, one node, or the form of a new one.
import type { PageProps } from "../shared";
import { CreateNode } from "./CreateNode";
import { NodeDetail } from "./NodeDetail";
import { NodesList } from "./NodesList";
import "./nodes.css";

export default function NodesPage(props: PageProps) {
  if (props.item === "new") return <CreateNode open={props.open} />;
  return <div className="mcx-nodes">{props.item ? <NodeDetail key={props.item} {...props} /> : <NodesList open={props.open} />}</div>;
}
