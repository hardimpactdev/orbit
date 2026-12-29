// A route: where it leads, who serves it, and what stopped it.
import { useState } from "react";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import {
  Card,
  Cards,
  Copy,
  Detail,
  DetailNotice,
  instanceById,
  instanceName,
  nodeById,
  PanelBarButton,
  PanelBarGroup,
  projectById,
  Property,
  PropertyLink,
  PropertyList,
  Status,
  Table,
  type PageProps,
} from "../shared";
import type { Route } from "./fixture";
import { RouteStatus } from "./RouteStatus";

export function RouteDetail({ route, open }: { route: Route; open: PageProps["open"] }) {
  const [copied, setCopied] = useState(false);
  const url = `https://${route.domain}`;
  const instance = route.targets[0] && instanceById(route.targets[0].instanceId);
  const project = route.projectId ? projectById(route.projectId) : undefined;
  const node = nodeById(route.nodeId);
  return (
    <Detail
      list="Routes"
      current={route.domain}
      onBack={() => open({})}
      title={route.domain}
      actions={
        <PanelBarGroup>
          <PanelBarButton
            icon={copied ? "check" : "copy"}
            label={copied ? "Copied" : "Copy URL"}
            onClick={async () => setCopied(await copyFeedText(url))}
            onPointerLeave={() => setCopied(false)}
          />
          <PanelBarButton icon="external-link" label="Open" onClick={() => window.open(url, "_blank", "noopener")} />
        </PanelBarGroup>
      }
      notices={
        route.failedStep && (
          <DetailNotice tone="error" lead={`Failed at ${route.failedStep}`}>
            <span className="mcx-routes-code">{route.errorCode}</span> <Copy value={route.errorCode!} label="Copy error code" />
          </DetailNotice>
        )
      }
      properties={
        <PropertyList>
          <Property icon="layers" label="Kind">
            {route.kind}
          </Property>
          <Property icon="globe" label="Publication">
            {route.publication}
          </Property>
          <Property icon="tag" label="Provenance">
            {route.provenance}
          </Property>
          <Property icon="circle" label="Status">
            <RouteStatus route={route} />
          </Property>
          <Property icon="target" label="Target">
            {instance ? (
              <PropertyLink onClick={() => open({ view: "instances", item: instance.id })}>{instanceName(instance)}</PropertyLink>
            ) : route.process ? (
              <PropertyLink onClick={() => open({ view: "processes", item: route.process!.id })}>{route.process.name}</PropertyLink>
            ) : (
              route.upstream
            )}
          </Property>
          {project && (
            <Property icon="folder-git" label="Project">
              <PropertyLink onClick={() => open({ view: "projects", item: project.id })}>{project.slug}</PropertyLink>
            </Property>
          )}
          {node && (
            <Property icon="server" label="Node">
              <PropertyLink onClick={() => open({ view: "nodes", item: node.id })}>{node.name}</PropertyLink>
            </Property>
          )}
          {route.cluster && (
            <Property icon="apps" label="Cluster">
              {route.cluster}
            </Property>
          )}
          {route.upstream && (
            <Property icon="plug" label="Upstream">
              {route.upstream}
              <Copy value={route.upstream} label="Copy upstream" />
            </Property>
          )}
        </PropertyList>
      }
    >
      {route.targets.length > 0 && (
        <div className="mcx-routes-parts">
          <Cards>
            <Card title="Targets" count={route.targets.length}>
              <Table
                label="Route targets"
                rows={route.targets}
                rowId={(target) => target.instanceId}
                onOpen={(target) => open({ view: "instances", item: target.instanceId })}
                columns={[
                  { key: "position", label: "Position", cell: (target) => target.position, width: "88px" },
                  {
                    key: "instance",
                    label: "Instance",
                    flex: true,
                    cell: (target) => instanceName(instanceById(target.instanceId)!),
                  },
                  {
                    key: "node",
                    label: "Node",
                    cell: (target) => nodeById(instanceById(target.instanceId)!.nodeId)?.name,
                    muted: true,
                    from: 440,
                  },
                  { key: "status", label: "Status", cell: () => <Status>Active</Status> },
                ]}
              />
            </Card>
          </Cards>
        </div>
      )}
    </Detail>
  );
}
