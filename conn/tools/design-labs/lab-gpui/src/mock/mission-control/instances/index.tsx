// The Instances page: the fleet's instances, one of them, and one of its deployments.
import { useState } from "react";
import {
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  NODES,
  Page,
  PanelBarButton,
  PROJECTS,
  Table,
  useLabChoice,
  type PageProps,
} from "../shared";
import { shortName } from "../../generatedName";
import { DeploymentDetail } from "./DeploymentDetail";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { Recording } from "../recording/Recording";
import { rowsOn } from "../recording/Rows";
import { RECORDS, recordsIn, type InstanceRecord } from "./fixture";
import { InstanceDetail, InstanceStatus, nameOf, placementOf } from "./InstanceDetail";
import "./instances.css";

/** The table's width from which it has all of its columns; the page's is 8px more (`instances.css`). */
const WIDE = 632;
const STATUSES = [...new Set(RECORDS.map((record) => record.status))].sort();

export default function InstancesPage({ item, section, sub, open }: PageProps) {
  // What was done here lasts as long as the page is open.
  const [all, setRecords] = useState(RECORDS);
  const fleet = useFleet();
  const records = recordsIn(all, fleet.scene);
  const change = (id: string) => (next: (now: InstanceRecord) => Partial<InstanceRecord>) =>
    setRecords((all) => all.map((record) => (record.id === id ? { ...record, ...next(record) } : record)));
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [project, setProject] = useState("");
  const [status, setStatus] = useState("");
  const state = useLabChoice("Mission Control", "instancesState", "Instances", ["ready", "loading", "error", "empty"]);

  /** The rows are of what is in production, and name it by its project. */
  const links = useLinks((record: InstanceRecord) => (record.kind === "production" ? `project:${record.projectId}` : undefined));
  const opening = useRowState(fleet, "visitors", "Visitors");

  if (item) {
    const record = records.find((entry) => entry.id === item);
    if (!record)
      return (
        <Missing list="Instances" current={item} onBack={() => open({})}>
          No instance {item}.
        </Missing>
      );
    if (section === "deployment")
      return (
        <DeploymentDetail
          key={sub}
          id={sub}
          name={nameOf(record)}
          deployment={record.deployments.find((deployment) => String(deployment.id) === sub)}
          onList={() => open({})}
          onInstance={() => open({ item })}
        />
      );
    return <InstanceDetail key={item} record={record} section={section} open={open} change={change(item)} />;
  }

  const query = search.trim().toLowerCase();
  const rows = records.filter(
    (record) =>
      (!node || record.nodeId === node) &&
      (!project || record.projectId === project) &&
      (!status || record.status === status) &&
      (!query ||
        [record.name, record.projectId, record.nodeId, record.branch, record.domain, record.status].some((field) =>
          field.toLowerCase().includes(query),
        )),
  );
  const filtered = !!(query || node || project || status);
  const reset = () => {
    setSearch("");
    setNode("");
    setProject("");
    setStatus("");
  };
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Instances" title={<span aria-hidden="true">Instances</span>}>
        {state === "empty" ? (
          <EmptyState icon="package" title="No instances">
            An instance runs one project on one node. The first one shows here once it is made.
          </EmptyState>
        ) : (
          <Failed title="Instances not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  return (
    <Page
      label="Instances"
      period={<PeriodFilter />}
      rows={
        <Recording
          history={fleet.history}
          tracks={rowsOn(fleet, { view: "instances" }, ["visitors", "deployments"])}
          open={open}
          waiting={loading}
          notes={{ ...opening.notes, ...(!fleet.history.sites.length && { visitors: "No site counts its visitors yet." }) }}
          {...links.rows}
        />
      }
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter label="Node" icon="server" value={node} options={NODES.map((entry) => entry.name)} onChange={setNode} />
          <Filter label="Project" icon="folder-git" value={project} options={PROJECTS.map((entry) => entry.slug).sort()} onChange={setProject} />
          <Filter label="Status" icon="circle-dot" value={status} options={STATUSES} onChange={setStatus} />
        </>
      }
      actions={
        filtered && (
          <PanelBarButton
            icon="close"
            label={`${rows.length} of ${records.length} shown. Reset`}
            data-tip={`${rows.length} of ${records.length} shown. Reset`}
            onClick={reset}
          >
            <span className="mcx-instances-count">
              {rows.length} of {records.length}
            </span>
          </PanelBarButton>
        )
      }
    >
      {loading ? (
        <Loading />
      ) : state === "error" ? (
        <Failed title="Instances not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : (
        <div className="mcx-list mcx-instances-list">
          <Table
            label="Instances"
            roomy
            {...links.list}
            rows={rows}
            rowId={(record) => record.id}
            onOpen={(record) => open({ item: record.id })}
            empty="No instance matches."
            detail={(record) => `${record.nodeId} · ${placementOf(record)} · ${record.domain}`}
            columns={[
              {
                key: "project",
                label: "Project",
                flex: true,
                // Narrow, without a column for the name, it is `project/name`.
                cell: (record) => (
                  <>
                    {record.projectId}
                    <span className="mcx-instances-name">/{shortName(record.name)}</span>
                  </>
                ),
                sort: (record) => record.projectId,
              },
              {
                key: "name",
                label: "Name",
                from: WIDE,
                flex: true,
                cell: (record) => <span data-tip={shortName(record.name) === record.name ? undefined : record.name}>{shortName(record.name)}</span>,
                sort: (record) => record.name,
              },
              { key: "node", label: "Node", from: WIDE, width: "96px", muted: true, cell: (record) => record.nodeId, sort: (record) => record.nodeId },
              { key: "placement", label: "Placement", from: 900, width: "128px", muted: true, cell: placementOf, sort: placementOf },
              { key: "domain", label: "Domain", from: WIDE, flex: true, muted: true, cell: (record) => record.domain, sort: (record) => record.domain },
              {
                key: "status",
                label: "Status",
                width: "120px",
                cell: (record) => <InstanceStatus status={record.status} />,
                sort: (record) => record.status,
              },
            ]}
          />
        </div>
      )}
    </Page>
  );
}
