// A deployment's own page: what it was, then its log, whole or one phase of it.
import { useState } from "react";
import {
  Card,
  Cards,
  Copy,
  Detail,
  Filter,
  Loading,
  LogPane,
  Missing,
  PanelBarButton,
  Property,
  PropertyList,
  Status,
  useLabChoice,
} from "../shared";
import { logOf, phasesOf, releaseOf, stamp, type Deployment } from "./fixture";

export const DeploymentStatus = ({ status }: Pick<Deployment, "status">) =>
  status === "Succeeded" ? <Status>{status}</Status> : <Status state={status === "Failed" ? "failed" : "running"}>{status}</Status>;

export function DeploymentDetail({
  name,
  deployment,
  id,
  onList,
  onInstance,
}: {
  /** The instance's. */
  name: string;
  deployment: Deployment | undefined;
  id: string;
  onList: () => void;
  onInstance: () => void;
}) {
  const state = useLabChoice("Mission Control", "deploymentState", "Deployment", ["ready", "loading", "no log"]);
  const [phase, setPhase] = useState("");
  const trail = { list: "Instances", via: { label: name, onOpen: onInstance }, onBack: onList };
  if (!deployment)
    return (
      <Missing {...trail} current={id}>
        No deployment {id}.
      </Missing>
    );
  const release = releaseOf(deployment);
  const phases = phasesOf(deployment);
  const lines = logOf(phase ? phases.filter((entry) => entry.label === phase) : phases);
  return (
    <Detail
      {...trail}
      current={`Release ${release}`}
      title={`Release ${release}`}
      properties={
        <PropertyList>
          <Property icon="branch" label="Branch">
            <span className="mc-cut">{deployment.branch}</span>
          </Property>
          <Property icon="commit" label="Commit">
            {deployment.commit.slice(0, 7)}
            <Copy value={deployment.commit} label="Copy commit" />
          </Property>
          <Property icon="clock" label="Started">
            {stamp(deployment.minutesAgo)}
          </Property>
          {deployment.seconds !== undefined && (
            <>
              <Property icon="check-circle" label="Finished">
                {stamp(deployment.minutesAgo - deployment.seconds / 60)}
              </Property>
              <Property icon="fast" label="Duration">
                {deployment.seconds}s
              </Property>
            </>
          )}
          <Property icon="circle" label="Status">
            <DeploymentStatus status={deployment.status} />
          </Property>
          {deployment.failedStep && (
            <Property icon="error-circle" label="Failed step">
              <span className="mc-cut mc-alarm">{deployment.failedStep}</span>
            </Property>
          )}
          {deployment.errorCode && (
            <Property icon="warning" label="Error code">
              <span className="mc-cut mc-alarm">{deployment.errorCode}</span>
            </Property>
          )}
          {deployment.bestEffort && (
            <Property icon="warning" label="Best-effort steps">
              <span className="mc-cut mc-warn" data-tip={deployment.bestEffort.join(", ")}>
                {deployment.bestEffort.join(", ")}
              </span>
            </Property>
          )}
          {deployment.selectedRelease && (
            <Property icon="tag" label="Selected release">
              {deployment.selectedRelease}
              <Copy value={deployment.selectedRelease} label="Copy release" />
            </Property>
          )}
          <Property icon="user" label="Triggered by">
            {deployment.by}
          </Property>
          {deployment.caller && (
            <Property icon="server" label="Caller Node">
              {deployment.caller}
            </Property>
          )}
        </PropertyList>
      }
    >
      <div className="mcx-instances-log">
        <Cards>
          <Card title="Log" {...(state === "ready" && { count: `${lines.length} lines` })}>
            {state === "loading" ? (
              <Loading />
            ) : (
              <LogPane
                label="Deployment log"
                lines={state === "no log" ? [] : lines}
                empty="No log lines yet."
                actions={
                  <>
                    <Filter
                      label="Phase"
                      icon="list"
                      value={phase}
                      all={`All phases (${phases.length})`}
                      options={phases.map((entry) => entry.label)}
                      onChange={setPhase}
                    />
                    <PanelBarButton icon="refresh" label="Reload" />
                  </>
                }
              />
            )}
          </Card>
        </Cards>
      </div>
    </Detail>
  );
}
