// Adds a machine to the fleet: where it is, how the Hub gets in, and what it is for.
import { useState } from "react";
import { Button, Checkbox, Detail, DetailNotice, Field, Status, TextLine, type PageProps } from "../shared";
import { later } from "../firewall/fixture";
import { useActionsFail } from "../firewall/RuleDialog";
import { NODE_RECORDS } from "./fixture";

const ROLES = [
  { role: "app-dev", description: "runs instances" },
  { role: "app-prod", description: "runs production instances" },
  { role: "gateway", description: "runs the Hub and the VPN hub" },
] as const;
const ADDRESS = /^(\d{1,3}\.){3}\d{1,3}$|^[0-9a-f:]+:[0-9a-f:]*$/i;
const HOST = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$/i;

const EMPTY = { name: "", wireguard: "", host: "", port: "22", user: "root", fingerprint: "" };
type Values = typeof EMPTY;

function problems(values: Values, roles: readonly string[]) {
  const port = Number(values.port);
  const found: Partial<Record<keyof Values | "roles", string>> = {
    ...(!/^[a-z0-9-]+$/.test(values.name) && { name: values.name ? "Use lowercase letters, digits and dashes." : "Required." }),
    ...(!ADDRESS.test(values.wireguard) && { wireguard: values.wireguard ? "Enter a WireGuard address, such as 192.0.2.15." : "Required." }),
    ...(!ADDRESS.test(values.host) && !HOST.test(values.host) && { host: values.host ? "Enter an address or a host name." : "Required." }),
    ...(!(Number.isInteger(port) && port > 0 && port < 65536) && { port: "A port is a number from 1 to 65535." }),
    ...(!values.user && { user: "Required." }),
    ...(!/^SHA256:[A-Za-z0-9+/]{43}$/.test(values.fingerprint) && { fingerprint: "Enter the approved SHA256 fingerprint of the host key." }),
    ...(!roles.length && { roles: "Pick at least one role." }),
  };
  return found;
}

export function CreateNode({ open }: Pick<PageProps, "open">) {
  const [values, setValues] = useState(EMPTY);
  const [roles, setRoles] = useState<readonly string[]>(["app-dev"]);
  const [errors, setErrors] = useState<ReturnType<typeof problems>>({});
  const [failure, setFailure] = useState(false);
  const [busy, setBusy] = useState(false);
  const fails = useActionsFail();
  function submit() {
    const found = problems(values, roles);
    setErrors(found);
    setFailure(false);
    if (Object.keys(found).length) return;
    setBusy(true);
    later(() => {
      setBusy(false);
      if (fails) return setFailure(true);
      const id = values.name;
      NODE_RECORDS.change((nodes) => [
        ...nodes.filter((node) => node.id !== id),
        {
          id,
          name: values.name,
          platform: "linux",
          roles,
          connection: "Online",
          health: "Healthy",
          heartbeat: "1s ago",
          report: "just now",
          architecture: "x86_64",
          version: "1.42.0",
          wireguard: values.wireguard,
          ssh: `${values.user}@${values.wireguard}:22`,
          tracked: false,
          checks: roles.map((name) => ({ family: "role", name, status: "ok" })),
        },
      ]);
      open({ item: id });
    }, 2400);
  }
  const field = (key: keyof Values, label: string, placeholder?: string) => (
    <Field label={label} {...(errors[key] && { error: errors[key] })}>
      <TextLine
        aria-label={label}
        aria-invalid={!!errors[key] || undefined}
        placeholder={placeholder}
        value={values[key]}
        disabled={busy}
        autoFocus={key === "name"}
        onChange={(event) => setValues({ ...values, [key]: event.target.value })}
      />
    </Field>
  );
  return (
    <Detail
      list="Nodes"
      current="New node"
      onBack={() => open({})}
      title="New node"
      notices={
        failure && (
          <DetailNotice tone="error" lead="Not added.">
            Node enrollment failed: ssh.unreachable.
          </DetailNotice>
        )
      }
    >
      <form
        className="mcx-nodes-form"
        aria-label="New node"
        noValidate
        onSubmit={(event) => {
          event.preventDefault();
          submit();
        }}
      >
        {field("name", "Node name", "node-5")}
        {field("wireguard", "WireGuard IP", "192.0.2.15")}
        {field("host", "SSH host", "203.0.113.15 or node-5.example.test")}
        <div className="mcx-firewall-pair">
          {field("port", "SSH port")}
          {field("user", "SSH user")}
        </div>
        {field("fingerprint", "Host key fingerprint", "SHA256:…")}
        <Field label="Roles" {...(errors.roles && { error: errors.roles })}>
          <div className="mcx-nodes-roles">
            {ROLES.map(({ role, description }) => (
              <label key={role}>
                <Checkbox
                  checked={roles.includes(role)}
                  disabled={busy}
                  onChange={(event) => setRoles(event.target.checked ? [...roles, role] : roles.filter((other) => other !== role))}
                />
                <span>{role}</span>
                <small>{description}</small>
              </label>
            ))}
          </div>
        </Field>
        <div className="mcx-nodes-form-actions">
          <Button type="submit" variant="primary" disabled={busy}>
            {busy ? "Adding node…" : "Create node"}
          </Button>
          <Button disabled={busy} onClick={() => open({})}>
            Cancel
          </Button>
          {busy && <Status state="running">Waiting for the node's enrollment to finish.</Status>}
        </div>
      </form>
    </Detail>
  );
}
