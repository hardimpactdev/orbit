// One project: its title and tabs stay where they are, and each tab has the rest of the page.
import { useState, type FormEvent } from "react";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import {
  Button,
  Card,
  Cards,
  Copy,
  Detail,
  Menu,
  PanelBarButton,
  PanelBarGroup,
  Property,
  PropertyList,
  StateIcon,
  Status,
  Table,
  TextLine,
  useConfirm,
  usePrompt,
  nodeById,
  type PageProps,
} from "../shared";
import { Dependencies } from "./Dependencies";
import { Documents } from "./Documents";
import { instancesOf, schedulesOf, type ProjectRecord, type ProjectSchedule } from "./fixture";
import { useFixture } from "./useFixture";

type Props = PageProps & { project: ProjectRecord; onCode: (code: string) => void };

export function Project({ project, item, section, sub, open, onCode }: Props) {
  const prompt = usePrompt();
  const confirm = useConfirm();
  // A draft in Documents: leaving it asks first
  const [draft, setDraft] = useState(false);
  const [extension] = useFixture("documentsExtension", "Documents extension", ["on", "loading", "off"]);
  const go = (next: string) => open({ item, section: next === "overview" ? "" : next });
  const command = `orbit project:show ${project.slug}`;
  return (
    <>
      <Detail
        list="Projects"
        current={project.slug}
        onBack={() => open({})}
        title={project.name}
        actions={
          <Menu
            label={`Actions for ${project.slug}`}
            entries={[
              { heading: project.slug },
              {
                label: "Copy show command",
                icon: "terminal",
                run: () => {
                  void copyFeedText(command);
                  prompt.tell(`${command} is copied. This page shows the same.`);
                },
              },
            ]}
          >
            {(opener) => (
              <PanelBarGroup>
                <PanelBarButton icon="more-horizontal" label={`Actions for ${project.slug}`} {...opener} />
              </PanelBarGroup>
            )}
          </Menu>
        }
        notices={prompt.view}
        tabs={[
          { id: "overview", label: "Overview" },
          { id: "dependencies", label: "Dependencies" },
          ...(extension === "off" && section !== "documents" ? [] : [{ id: "documents", label: "Documents" }]),
        ]}
        section={section}
        onSection={(next) => {
          if (next === (section || "overview")) return;
          if (!draft) return go(next);
          confirm.ask({
            title: "Discard unsaved draft?",
            body: "You have unsaved changes in Documents. Leaving this section will discard them.",
            confirm: "Discard",
            destructive: true,
            run: () => go(next),
          });
        }}
      >
        {section === "dependencies" ? (
          <Dependencies project={project.id} />
        ) : section === "documents" ? (
          <Documents
            project={project}
            extension={extension}
            open={sub}
            onOpen={(id) => open({ item, section, sub: id })}
            onDraft={setDraft}
          />
        ) : (
          <Overview project={project} open={open} onCode={onCode} onSaid={prompt.tell} />
        )}
      </Detail>
      {confirm.view}
    </>
  );
}

function Overview({
  project,
  open,
  onCode,
  onSaid,
}: Pick<Props, "project" | "open" | "onCode"> & { onSaid: (text: string) => void }) {
  const instances = instancesOf(project.id);
  const schedules = schedulesOf(project.id);
  return (
    <Cards>
      <Card title="Properties">
        <PropertyList>
          <Property icon="tag" label="Slug">
            <span className="mc-cut">{project.slug}</span>
            <Copy value={project.slug} label="Copy slug" />
          </Property>
          <Property icon="folder-git" label="Repository">
            <span className="mc-cut">{project.url}</span>
            <Copy value={project.url} label="Copy repository" />
          </Property>
          <Property icon="branch" label="Default branch">
            {project.branch}
          </Property>
          <Property icon="folder" label="Root">
            <span className="mc-cut">{project.root ?? "—"}</span>
          </Property>
          <Property icon="checklist" label="Code">
            <Code key={project.code} project={project} onCode={onCode} onSaid={onSaid} />
          </Property>
        </PropertyList>
      </Card>
      <Card title="Instances" count={instances.length}>
        <Table
          label="Instances"
          rows={instances}
          rowId={(instance) => instance.id}
          onOpen={(instance) => open({ view: "instances", item: instance.id })}
          sortedBy={{ key: "name" }}
          empty="None."
          detail={(instance) => `${instance.kind} · ${instance.domain}`}
          columns={[
            { key: "name", label: "Name", cell: (i) => <span data-tip={i.name}>{i.name}</span>, sort: (i) => i.name, flex: true },
            { key: "node", label: "Node", cell: (i) => nodeById(i.nodeId)?.name ?? "—", sort: (i) => i.nodeId, width: "12%", muted: true },
            { key: "placement", label: "Placement", cell: (i) => i.kind, sort: (i) => i.kind, from: 640, width: "14%", muted: true },
            { key: "domain", label: "Domain", cell: (i) => i.domain, sort: (i) => i.domain, from: 640, flex: true, muted: true },
            {
              key: "status",
              label: "Status",
              cell: (i) =>
                i.status === "Failed" ? (
                  <Status state="failed">Failed</Status>
                ) : i.status === "Creating" ? (
                  <Status state="running">Creating</Status>
                ) : (
                  <Status>{i.status}</Status>
                ),
              sort: (i) => i.status,
              width: "14%",
            },
          ]}
        />
      </Card>
      <Card title="Schedules" count={schedules.length}>
        <Table
          label="Schedules"
          rows={schedules}
          rowId={(schedule) => schedule.id}
          onOpen={(schedule) => open({ view: "schedules", item: schedule.id })}
          sortedBy={{ key: "name" }}
          empty="None."
          detail={(schedule) => schedule.calendar}
          columns={[
            { key: "name", label: "Name", cell: (s) => s.name, sort: (s) => s.name, flex: true },
            { key: "instance", label: "Instance", cell: (s) => s.instance, sort: (s) => s.instance, width: "26%", muted: true },
            { key: "calendar", label: "Calendar", cell: (s) => s.calendar, sort: (s) => s.calendar, from: 640, flex: true, muted: true },
            {
              key: "last",
              label: "Last run",
              cell: (s) => <LastRun schedule={s} />,
              sort: lastRun,
              width: "14%",
            },
          ]}
        />
      </Card>
    </Cards>
  );
}

const lastRun = (schedule: ProjectSchedule) =>
  schedule.lastResult === "failed" ? "Failed" : schedule.lastResult ? "Succeeded" : "Never";
/** How it ended, with a sign before it when the schedule itself does not run. */
function LastRun({ schedule }: { schedule: ProjectSchedule }) {
  const off = !schedule.enabled ? "This schedule is off" : schedule.status === "failed" ? "This schedule could not be set up" : "";
  const words = lastRun(schedule);
  if (words === "Failed") return <Status state="failed">{words}</Status>;
  return (
    <span className="mcx-projects-last">
      {off && <StateIcon state="attention" label={off} />}
      <Status>{words}</Status>
    </span>
  );
}

/** Three capitals, changed where they stand. Save shows once there is something to save. */
function Code({
  project,
  onCode,
  onSaid,
}: {
  project: ProjectRecord;
  onCode: (code: string) => void;
  onSaid: (text: string) => void;
}) {
  const [code, setCode] = useState(project.code ?? "");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const [answer] = useFixture("projectCode", "Saving a project's code", ["works", "fails"]);
  const changed = code !== (project.code ?? "");
  const valid = /^[A-Z]{3}$/.test(code);
  function save(event: FormEvent) {
    event.preventDefault();
    if (!changed || !valid || saving) return;
    setSaving(true);
    setTimeout(() => {
      setSaving(false);
      if (answer === "fails") return setError("Another project has this code.");
      onCode(code);
      onSaid(`The project's code is ${code} now.`);
    }, 500);
  }
  return (
    <form className="mcx-projects-code" onSubmit={save}>
      <TextLine
        aria-label="Project code"
        aria-invalid={(changed && !valid) || undefined}
        placeholder="ABC"
        maxLength={3}
        value={code}
        disabled={saving}
        onChange={(event) => {
          setCode(event.target.value.toUpperCase());
          setError("");
        }}
      />
      {changed && (
        <Button type="submit" disabled={!valid || saving}>
          {saving ? "Saving…" : "Save"}
        </Button>
      )}
      {error && (
        <span className="mc-cut mc-alarm" role="alert">
          {error}
        </span>
      )}
    </form>
  );
}
