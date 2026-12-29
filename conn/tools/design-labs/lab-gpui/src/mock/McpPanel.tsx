// The MCP panel (`?panel=mcp`), from Conn's MCP add-on (`apps/gpui/panels/mcp`): its controls in their
// order, labels and states, with its rounded toolbars in the lab's shared bar. The server is a fixture.
import {
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import {
  argumentsFromFields,
  fieldsFromSchema,
  type McpField,
} from "../../../lab-shared/mcpFields";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import HighlightedCode from "../../../lab-ios/src/components/HighlightedCode";
import { MarkdownText } from "../../../lab-ios/src/components/Markdown";
import { formatMs } from "../../../lab-shared/formatMs";
import { Checkbox } from "./Checkbox";
import { Icon } from "./Icon";
import { LabProjectContext } from "./LabProjectContext";
import { useLabChoice, writeChoice, type LabChoice } from "./labState";
import { Menu, type MenuEntry } from "./Menu";
import {
  PanelBar,
  PanelBarButton,
  PanelBarField,
  PanelBarDivider,
  PanelBarFigures,
  PanelBarGroup,
  PanelBarPlay,
  PanelBarSearch,
  PanelBarSpacer,
  PanelBarTabs,
  PanelBarText,
} from "./PanelBar";
import {
  catalog,
  demoCommand,
  demoUrl,
  draft,
  fixtureId,
  handshake,
  initialServer,
  invoke,
  listings,
  protocol,
  record,
  serverInfo,
  type Catalog,
  type Draft,
  type Entry,
  type Exchange,
  type Pair,
  type Transport,
} from "./mcpFixture";
import { Pill, type Tone } from "./Pill";
import { TextBox, TextLine } from "./TextBox";
import "./DataSyntax.css";
import "./NameValueRows.css";
import "./McpPanel.css";

type Section = Catalog | "Log" | "Server";
const sections: Section[] = ["Tools", "Resources", "Prompts", "Log", "Server"];
const transports: Record<Transport, string> = { STDIO: "Local command", HTTP: "Streamable HTTP", SSE: "Legacy SSE" };
const action = { Tools: "Call tool", Resources: "Read resource", Prompts: "Get prompt" };
const nouns = { Tools: "tool", Resources: "resource", Prompts: "prompt" };
const target = (s: Draft) => (s.transport === "STDIO" ? s.command : s.url).trim();
const label = (s: Draft) => s.name.trim() || target(s) || "New server";
const json = (data: unknown) => JSON.stringify(data, null, 2);

const choice = (key: string, name: string, options: readonly string[]): LabChoice => ({
  kind: "choice",
  section: "MCP",
  key,
  label: name,
  options,
  fallback: options[0]!,
});
const connectionChoice = choice("connection", "Connection", [
  "connected",
  "not connected",
  "connecting",
  "error",
  "session replaced",
  "no host",
]);
const listsChoice = choice("lists", "Lists", ["filled", "loading", "empty", "error", "tools only"]);
const callChoice = choice("call", "Call", ["as called", "running", "refused", "tool error"]);
const sectionChoice = choice("section", "Section", sections);
const detailChoice = choice("detail", "Item detail", ["Overview", "Playground"]);
const useChoice = ({ section, key, label, options, fallback }: LabChoice) =>
  useLabChoice(section, key, label, options, fallback);

type Workspace = { servers: Draft[]; selected: string };
const projects = new Map<string, Workspace>();
function initialWorkspace(project: string) {
  const saved = projects.get(project);
  if (saved) return saved;
  const first = initialServer();
  return { servers: [first], selected: first.id };
}

/** A saved value: typing replaces it, Enter or leaving the field saves, Escape keeps the old one.
 *  A target and a secret show only as the placeholder; the host never sends them back as text. */
function useEdit(value: string, onSave: (value: string) => void) {
  const [typed, setTyped] = useState<string | null>(null);
  const cancelled = useRef(false);
  return {
    value: typed ?? value,
    onChange: (event: { target: { value: string } }) => setTyped(event.target.value),
    onBlur: () => {
      if (!cancelled.current && typed !== null) onSave(typed);
      cancelled.current = false;
      setTyped(null);
    },
    onKeyDown: (event: KeyboardEvent<HTMLInputElement>) => {
      if (event.key === "Escape") cancelled.current = true;
      else if (event.key !== "Enter" || event.metaKey || event.ctrlKey) return;
      event.preventDefault();
      event.currentTarget.blur();
    },
  };
}
function Edit({
  name,
  value,
  placeholder,
  secret,
  part,
  onSave,
}: {
  name: string;
  value: string;
  placeholder: string;
  secret?: boolean;
  /** Which part of a row of name and value it is; without it, it is a field of its own. */
  part?: "name" | "value";
  onSave: (value: string) => void;
}) {
  const props = {
    "aria-label": name,
    type: secret ? "password" : "text",
    placeholder,
    ...useEdit(value, onSave),
  };
  return part ? <input autoComplete="off" spellCheck={false} data-field={part} {...props} /> : <TextLine {...props} />;
}
const Empty = ({ children }: { children: ReactNode }) => (
  <div className="mcp-empty" role="status">
    {children}
  </div>
);
const Notice = ({ children }: { children: ReactNode }) => (
  <div className="mcp-notice" role="alert">
    {children}
  </div>
);

function PairEditor({
  pairs,
  field,
  change,
}: {
  pairs: Pair[];
  field: "header" | "variable";
  change: (pairs: Pair[]) => void;
}) {
  const [reveal, setReveal] = useState(false);
  function patch(id: string, edit: Partial<Pair>) {
    change(pairs.map((row) => (row.id === id ? { ...row, ...edit } : row)));
  }
  return (
    <div className="mcp-pairs">
      <span>{field === "header" ? "Headers" : "Environment variables"}</span>
      {pairs.map((pair) => (
        <PanelBarGroup key={pair.id} className="name-value-row" role="group" aria-label={pair.name || `New ${field}`}>
          <Checkbox
            aria-label={"Enable " + (pair.name || field)}
            checked={pair.enabled}
            onChange={(e) => patch(pair.id, { enabled: e.target.checked })}
          />
          <PanelBarDivider />
          <Edit
            part="name"
            name={field + " name"}
            placeholder="Name"
            value={pair.name}
            onSave={(name) => patch(pair.id, { name })}
          />
          <PanelBarDivider />
          <Edit
            part="value"
            name={"Replace value for " + (pair.name || field)}
            placeholder={pair.value ? "Saved value" : "Value"}
            value=""
            secret={!reveal}
            onSave={(value) => patch(pair.id, { value })}
          />
          {pair.value && (
            <button
              type="button"
              aria-label="Clear saved value"
              data-tip="Clear saved value"
              onClick={() => patch(pair.id, { value: "" })}
            >
              <Icon name="clear-circle" />
            </button>
          )}
          <button
            type="button"
            aria-label={"Remove " + (pair.name || field)}
            data-tip={"Remove " + field}
            onClick={() => change(pairs.filter((p) => p.id !== pair.id))}
          >
            <Icon name="close" />
          </button>
        </PanelBarGroup>
      ))}
      <button
        type="button"
        className="mcp-action"
        onClick={() => change([...pairs, { id: fixtureId(), name: "", value: "", enabled: true }])}
      >
        <Icon name="add" />
        Add {field}
      </button>
      {pairs.length > 0 && (
        <label className="mcp-check">
          <Checkbox checked={reveal} onChange={(e) => setReveal(e.target.checked)} />
          Show typed values
        </label>
      )}
    </div>
  );
}
function ServerView({
  server,
  live,
  change,
}: {
  server: Draft;
  live: boolean;
  change: (patch: Partial<Draft>) => void;
}) {
  return (
    <div className="mcp-server mcp-scroll">
      {live && (
        <section className="mcp-info">
          <strong>{serverInfo.title}</strong> <code>{serverInfo.version}</code>{" "}
          <small>{protocol}</small>
          <div>
            {["tools", "resources", "prompts", "logging"].map((c) => (
              <small key={c}>{c}</small>
            ))}
          </div>
          <p>{serverInfo.instructions}</p>
        </section>
      )}
      <label>
        Name
        <Edit
          name="name"
          value={server.name}
          placeholder={label({ ...server, name: "" })}
          onSave={(name) => change({ name })}
        />
      </label>
      {server.transport === "STDIO" && (
        <label>
          Folder on this machine
          <Edit name="cwd" value={server.cwd} placeholder="Project folder" onSave={(cwd) => change({ cwd })} />
        </label>
      )}
      {server.transport === "STDIO" ? (
        <PairEditor pairs={server.env} field="variable" change={(env) => change({ env })} />
      ) : (
        <PairEditor
          pairs={server.headers}
          field="header"
          change={(headers) => change({ headers })}
        />
      )}
    </div>
  );
}

const isJson = (text: string) => {
  try {
    return typeof JSON.parse(text) === "object";
  } catch {
    return false;
  }
};
/** What came back, under its own row of tabs, which is there before too. */
function Result({ result, failed, children }: { result: Exchange | undefined; failed: boolean; children?: ReactNode }) {
  const [view, setView] = useState<"Result" | "JSON">("Result");
  const [raw, setRaw] = useState(false);
  const [copied, setCopied] = useState(false);
  const payload = result?.result as
    | {
        content?: { text: string }[];
        contents?: { text: string; uri: string; mimeType: string }[];
        messages?: { role: string; content: { text: string } }[];
      }
    | undefined;
  const content =
    payload?.content?.[0]?.text ??
    payload?.contents?.[0]?.text ??
    payload?.messages?.[0]?.content.text ??
    "";
  const showJson = view === "JSON";
  const text = showJson ? json(failed ? { ...result?.result, isError: true } : result?.result) : content;
  const formats = !!content && !isJson(content);
  const role = payload?.messages?.[0]?.role;
  const resource = payload?.contents?.[0];
  return (
    <>
      <PanelBar line label="Response toolbar">
        <PanelBarTabs
          underline
          label="Response"
          tabs={[
            failed ? { id: "Result", count: "Error", tone: "error", label: "Result, error" } : { id: "Result" },
            { id: "JSON" },
          ]}
          active={view}
          onPick={(next) => {
            setView(next);
            setCopied(false);
          }}
        />
        {payload && (
          <>
            <PanelBarFigures>{result?.durationMs === undefined ? [] : [formatMs(result.durationMs)]}</PanelBarFigures>
            <PanelBarGroup role="group" aria-label="Response content">
              {formats && !showJson && (
                <PanelBarButton
                  label={raw ? "Show formatted" : "Show raw Markdown"}
                  aria-pressed={raw}
                  icon={raw ? "list" : "file-code"}
                  onClick={() => setRaw(!raw)}
                />
              )}
              <PanelBarButton
                label={copied ? "Copied" : showJson ? "Copy JSON" : "Copy raw text"}
                icon={copied ? "check" : "copy"}
                onClick={async () => setCopied(await copyFeedText(text))}
              />
            </PanelBarGroup>
          </>
        )}
      </PanelBar>
      {!payload ? (
        children
      ) : (
        <div className="mcp-output data-syntax panel-bar-scroller">
          {failed && (
            <span role="alert" className="mcp-said">
              The call returned an error.
            </span>
          )}
          {!showJson && resource && (
            <p>
              {resource.uri} · {resource.mimeType}
            </p>
          )}
          {!showJson && role && <span className="mcp-message-role">{role}</span>}
          {!showJson && !text ? (
            <p>The server returned no content.</p>
          ) : !showJson && formats ? (
            raw ? (
              <pre>{text}</pre>
            ) : (
              <MarkdownText markdown={text} />
            )
          ) : (
            <pre>
              <HighlightedCode code={text} language="json" />
            </pre>
          )}
        </div>
      )}
    </>
  );
}

function ArgumentValue({
  field,
  value,
  onChange,
  ...described
}: {
  field: McpField;
  value: string;
  onChange: (value: string) => void;
  id: string;
  "aria-invalid": boolean;
  "aria-describedby": string | undefined;
}) {
  const props = { "aria-description": field.description ?? undefined, ...described };
  switch (field.type) {
    case "boolean":
      return (
        <Checkbox {...props} checked={value === "true"} onChange={(event) => onChange(String(event.target.checked))} />
      );
    case "enum":
      return (
        <Menu
          label={field.name}
          align="start"
          entries={field.options.map((option) => ({
            label: option,
            checked: option === value,
            run: () => onChange(option),
          }))}
        >
          {(opener) => (
            <button type="button" className="text-line mcp-choice" {...props} data-empty={!value || undefined} {...opener}>
              <span>{value || "Choose…"}</span>
              <Icon name="chevron-down" />
            </button>
          )}
        </Menu>
      );
    case "json":
      return <TextBox {...props} language="json" value={value} onChange={(event) => onChange(event.target.value)} placeholder="{}" />;
    default:
      return (
        <TextLine
          {...props}
          value={value}
          onChange={(event) => onChange(event.target.value)}
          inputMode={field.type === "string" ? undefined : "decimal"}
        />
      );
  }
}

/** The asterisk is read as the word. */
const FieldName = ({ field }: { field: McpField }) => (
  <span>
    <code>{field.name}</code>
    {field.required && (
      <>
        <span className="mcp-required" aria-hidden="true">
          *
        </span>
        <span className="mcp-said">required</span>
      </>
    )}
  </span>
);

/** One argument: its label, with its type, over its input. A checkbox stands before its label instead. What is
 *  wrong with it stands under it. */
function Argument({
  field,
  value,
  error,
  onChange,
}: {
  field: McpField;
  value: string;
  error: string | undefined;
  onChange: (value: string) => void;
}) {
  const id = useId();
  const input = (
    <ArgumentValue
      id={id}
      field={field}
      value={value}
      onChange={onChange}
      aria-invalid={!!error}
      aria-describedby={error ? id + "-error" : undefined}
    />
  );
  const box = field.type === "boolean";
  return (
    <div className="mcp-argument" data-invalid={!!error || undefined}>
      <label
        className="mcp-argument-label"
        htmlFor={id}
        data-tip={[field.type, field.required && "required", field.description].filter(Boolean).join(" · ")}
        // It would press the button of a choice, which opens its menu
        onClick={(event) => {
          if (field.type !== "enum") return;
          event.preventDefault();
          event.currentTarget.control?.focus();
        }}
      >
        {box && input}
        <span className="mcp-argument-name">
          <FieldName field={field} />
          <small>{field.type}</small>
        </span>
      </label>
      {!box && input}
      {error && (
        <p id={id + "-error"} role="alert">
          {error}
        </p>
      )}
    </div>
  );
}

/** They scroll in the form's place, and fade out at its bottom while there are more (as a lane's cards do). */
function Arguments({ children }: { children: ReactNode }) {
  const list = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const area = list.current?.parentElement;
    if (!area || !list.current) return;
    const sync = () => area.toggleAttribute("data-fade-bottom", area.scrollHeight - area.clientHeight - area.scrollTop > 0.5);
    sync();
    area.addEventListener("scroll", sync, { passive: true });
    const observer = new ResizeObserver(sync);
    observer.observe(area);
    observer.observe(list.current);
    return () => {
      observer.disconnect();
      area.removeEventListener("scroll", sync);
      area.removeAttribute("data-fade-bottom");
    };
  }, []);
  return (
    <div className="mcp-arguments" ref={list}>
      {children}
    </div>
  );
}

const toolHints = [
  ["readOnlyHint", "read-only", "Reads data without making changes.", "success"],
  ["destructiveHint", "destructive", "May remove or overwrite data.", "warning"],
  ["idempotentHint", "idempotent", "Repeating the same call has no additional effect.", "neutral"],
  ["openWorldHint", "open world", "May interact with external systems.", "neutral"],
] as const;
/** A type has the colour that such a value has in the result. */
const typeTones: Record<McpField["type"], Tone> = {
  string: "string",
  number: "number",
  integer: "number",
  boolean: "number",
  enum: "choice",
  json: "object",
};

function FieldsList({ name, fields, schema }: { name: string; fields: readonly McpField[]; schema: Entry["inputSchema"] }) {
  const id = useId();
  return (
    <section aria-labelledby={id}>
      <h3 className="mcp-part-name" id={id}>
        {name} <small>{fields.length}</small>
      </h3>
      {fields.map((field) => {
        const examples = schema?.properties[field.name]?.examples;
        return (
          <div className="mcp-field" key={field.name}>
            <span className="mcp-field-name">
              <FieldName field={field} />
              <Pill tone={typeTones[field.type]}>{field.type}</Pill>
            </span>
            {field.description && <span>{field.description}</span>}
            {field.options.length > 0 && <code>{field.options.join(" | ")}</code>}
            {!!examples?.length && (
              <span className="mcp-field-examples">
                {examples.length === 1 ? "Example" : "Examples"}{" "}
                <code>{examples.map((value) => JSON.stringify(value)).join(", ")}</code>
              </span>
            )}
          </div>
        );
      })}
    </section>
  );
}

/** What the item is, then its parts, each under a row with its name. */
function Overview({
  item,
  kind,
  fields,
  server,
  change,
}: {
  item: Entry;
  kind: Catalog;
  fields: readonly McpField[];
  server: Draft;
  change: (patch: Partial<Draft>) => void;
}) {
  const exampleInputs = [...new Set(item.inputSchema?.examples?.map(json))];
  return (
    <div className="mcp-overview mcp-scroll data-syntax">
      <div className="mcp-item-summary">
        <div className="mcp-item-title">
          <strong>{item.title ?? item.name}</strong>
          {item.title && kind !== "Resources" && <code>{item.name}</code>}
          {toolHints.map(
            ([hint, label, description, tone]) =>
              item.annotations?.[hint] === true && (
                <Pill tone={tone} data-tip={description} key={hint}>
                  {label}
                </Pill>
              ),
          )}
          {kind === "Resources" && <Pill>application/json</Pill>}
        </div>
        <p>{item.description}</p>
        {item.uri && <code>{item.uri}</code>}
      </div>
      {kind !== "Resources" &&
        (fields.length > 0 ? (
          <FieldsList name="Arguments" fields={fields} schema={item.inputSchema} />
        ) : (
          <p className="mcp-part-none">This {nouns[kind]} takes no arguments.</p>
        ))}
      {exampleInputs.length > 0 && (
        <details
          open={!server.examplesClosed}
          onToggle={(event) => {
            const examplesClosed = !event.currentTarget.open;
            if (examplesClosed !== !!server.examplesClosed) change({ examplesClosed });
          }}
        >
          <summary className="mcp-part-name">
            Example inputs <small>{exampleInputs.length}</small>
            <Icon name="chevron-right" />
          </summary>
          {exampleInputs.map((example) => (
            <pre key={example}>
              <HighlightedCode code={example} language="json" />
            </pre>
          ))}
        </details>
      )}
    </div>
  );
}

function schemaOf(item: Entry) {
  return (
    item.inputSchema ??
    (item.field && { properties: { [item.field.name]: item.field }, required: [item.field.name] })
  );
}
/** The JSON editor's text. What the form holds that is no value yet is kept aside, as typed. */
function toJson(fields: readonly McpField[], values: Readonly<Record<string, string>>) {
  const held: Record<string, string> = {};
  const args: Record<string, unknown> = {};
  for (const field of fields) {
    const one = argumentsFromFields([{ ...field, required: false }], values);
    if ("error" in one) held[field.name] = values[field.name] ?? "";
    else Object.assign(args, one.arguments);
  }
  return { text: json(args), held };
}
function fromJson(text: string): Record<string, unknown> | undefined {
  try {
    const parsed: unknown = JSON.parse(text);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? (parsed as Record<string, unknown>) : undefined;
  } catch {
    return undefined;
  }
}
const NOT_AN_OBJECT = "Arguments must be a JSON object.";

/** One tool, resource or prompt under its own bar: what it is, or its arguments and what came back. */
function Item({
  item,
  kind,
  server,
  change,
}: {
  item: Entry;
  kind: Catalog;
  server: Draft;
  change: (patch: Partial<Draft>) => void;
}) {
  const detail = useChoice(detailChoice);
  const call = useChoice(callChoice);
  const form = useId();
  const fields = fieldsFromSchema(schemaOf(item));
  const [calling, setCalling] = useState(false);
  /** What is wrong, and with which argument, if it is about one. */
  const [error, setError] = useState<{ text: string; field?: string } | null>(null);
  const [text, setText] = useState<string | null>(null);
  const [held, setHeld] = useState<Record<string, string>>({});
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);
  // The argument can be scrolled out of sight
  useEffect(() => {
    if (error?.field) document.getElementById(form)?.querySelector("[data-invalid]")?.scrollIntoView({ block: "nearest" });
  }, [error, form]);
  const key = kind + ":" + item.name;
  const values = server.values[key] ?? {};
  const running = calling || call === "running";
  const latest = useRef(server);
  latest.current = server;

  const setValues = (next: Record<string, string>) => {
    setError(null);
    change({ values: { ...server.values, [key]: next } });
  };
  function toggleEditor() {
    setError(null);
    if (text === null) {
      const next = toJson(fields, values);
      setText(next.text);
      setHeld(next.held);
      return;
    }
    const args = fromJson(text);
    if (!args) return setError({ text: NOT_AN_OBJECT });
    setValues({
      ...Object.fromEntries(
        fields.map(({ name, type }) => [
          name,
          args[name] === undefined ? "" : type === "json" ? json(args[name]) : String(args[name]),
        ]),
      ),
      ...held,
    });
    setHeld({});
    setText(null);
  }
  function run(event: FormEvent) {
    event.preventDefault();
    if (running) return;
    let args: Record<string, unknown> | undefined;
    if (text !== null) {
      args = fromJson(text);
      if (!args) return setError({ text: NOT_AN_OBJECT });
      if (Object.keys(held).length) return setError({ text: `Fix or discard the unfinished values first: ${Object.keys(held).join(", ")}.` });
    } else {
      const missing = fields.find((field) => field.required && !(values[field.name] ?? field.defaultText).trim());
      if (missing) return setError({ field: missing.name, text: missing.name + " is required." });
      args = {};
      for (const field of fields) {
        const parsed = argumentsFromFields([field], values);
        if ("error" in parsed) return setError({ field: field.name, text: parsed.error });
        Object.assign(args, parsed.arguments);
      }
    }
    const input = item.inputSchema ? JSON.stringify(args) : item.field ? String(args[item.field.name] ?? "") : "";
    setError(null);
    setCalling(true);
    timer.current = window.setTimeout(() => {
      const next = invoke(kind, item, input);
      setCalling(false);
      if (call !== "as called") writeChoice(callChoice, "as called");
      change({ ...record(latest.current, [next]), calls: { ...latest.current.calls, [key]: next } });
    }, 300);
  }

  const sample = () => invoke(kind, item, item.inputSchema?.examples ? JSON.stringify(item.inputSchema.examples[0]) : "476");
  const result = call === "tool error" ? (server.calls[key]?.result ? server.calls[key] : sample()) : server.calls[key];
  const refused = call === "refused" ? "MCP error -32602: The arguments do not match the tool's schema." : result?.error;
  return (
    <section className="mcp-item">
      <PanelBar line underLine label="Item toolbar">
        <PanelBarTabs
          underline
          label="Item detail"
          tabs={[{ id: "Overview" }, { id: "Playground" }]}
          active={detail as "Overview" | "Playground"}
          onPick={(next) => writeChoice(detailChoice, next)}
        />
        {detail === "Playground" && (
          <>
            <PanelBarSpacer />
            {kind === "Tools" && (
              <PanelBarGroup>
                <PanelBarButton
                  icon="code"
                  label={text === null ? "Edit arguments as JSON" : "Edit arguments as a form"}
                  aria-pressed={text !== null}
                  onClick={toggleEditor}
                />
              </PanelBarGroup>
            )}
            <PanelBarPlay
              type="submit"
              form={form}
              label={action[kind]}
              running={running && (kind === "Tools" ? "Calling…" : action[kind])}
            />
          </>
        )}
      </PanelBar>
      {detail === "Overview" ? (
        <Overview item={item} kind={kind} fields={fields} server={server} change={change} />
      ) : (
        <>
          <form
            id={form}
            className="mcp-call"
            onSubmit={run}
            onKeyDown={(event) => {
              if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) run(event);
            }}
          >
            <div className="mcp-call-body data-syntax panel-bar-scroller">
              {text !== null ? (
                <>
                  <TextBox
                    language="json"
                    aria-label="Arguments (JSON object)"
                    value={text}
                    onChange={(event) => {
                      setText(event.target.value);
                      setError(null);
                    }}
                  />
                  {error && <Notice>{error.text}</Notice>}
                  {item.inputSchema && (
                    <details className="mcp-input-examples">
                      <summary>Input schema</summary>
                      <pre>
                        <HighlightedCode code={json(item.inputSchema)} language="json" />
                      </pre>
                    </details>
                  )}
                </>
              ) : fields.length > 0 ? (
                <Arguments>
                  {fields.map((field) => (
                    <Argument
                      key={field.name}
                      field={field}
                      value={values[field.name] ?? field.defaultText}
                      error={error?.field === field.name ? error.text : undefined}
                      onChange={(value) => setValues({ ...values, [field.name]: value })}
                    />
                  ))}
                </Arguments>
              ) : (
                <p className="name-value-empty">This {nouns[kind]} takes no arguments.</p>
              )}
              {Object.keys(held).length > 0 && (
                <p role="status" className="mcp-field-warning">
                  Unfinished values are kept aside as typed ({Object.keys(held).join(", ")}): fix them or discard them
                  before calling.
                </p>
              )}
              {Object.entries(held).map(([name, typed]) => (
                <div key={name} className="mcp-held">
                  <span>
                    Unfinished <code>{name}</code>, kept aside as typed (enter a valid value or discard it):
                  </span>
                  <pre>{typed}</pre>
                  <button
                    type="button"
                    className="mcp-action"
                    onClick={() => setHeld(Object.fromEntries(Object.entries(held).filter(([other]) => other !== name)))}
                  >
                    Discard {name}
                  </button>
                </div>
              ))}
            </div>
          </form>
          <Result key={key + server.seq} result={running || refused ? undefined : result} failed={!running && (!!refused || (!!result && call === "tool error"))}>
            {running ? (
              <Empty>Running…</Empty>
            ) : refused ? (
              <Notice>{refused}</Notice>
            ) : (
              <Empty>
                {kind === "Tools"
                  ? "Call the tool to see its result."
                  : kind === "Resources"
                    ? "Read the resource to see its contents."
                    : "Get the prompt to see its messages."}
              </Empty>
            )}
          </Result>
        </>
      )}
    </section>
  );
}

function CatalogView({
  kind,
  lists,
  chosen,
  select,
  server,
  change,
}: {
  kind: Catalog;
  lists: string;
  chosen: Entry | undefined;
  select: (entry: Entry) => void;
  server: Draft;
  change: (patch: Partial<Draft>) => void;
}) {
  const [search, setSearch] = useState("");
  const listed = lists === "filled" || lists === "tools only" ? catalog[kind] : [];
  const needle = search.trim().toLowerCase();
  const items = listed.filter((x) => `${x.title ?? ""} ${x.name} ${x.description}`.toLowerCase().includes(needle));
  const item = listed.length ? (chosen ?? listed[0]) : undefined;
  const lower = kind.toLowerCase();
  return (
    <div className="mcp-catalog">
      <aside className="mcp-items">
        <PanelBar role="search" label={"Filter " + lower}>
          <PanelBarSearch label={"Filter " + lower} placeholder={kind} value={search} onChange={setSearch} />
        </PanelBar>
        <div className="mcp-items-list side-list" role="group" aria-label={kind}>
          {lists === "error" && (
            <p className="mcp-items-error" role="alert">
              <Icon name="error-circle" />
              <span>MCP error -32603: Internal error</span>
            </p>
          )}
          {items.map((entry) => (
            <div key={entry.name}>
              {kind === "Resources" && entry.field && !needle && <small>Templates</small>}
              <button type="button" aria-pressed={entry === item} onClick={() => select(entry)}>
                <span>{entry.title ?? entry.name}</span>
              </button>
            </div>
          ))}
          {!items.length && <p>{lists === "loading" ? "Loading…" : needle ? "No matches" : `No ${lower}`}</p>}
        </div>
      </aside>
      {item ? (
        <Item key={item.name} item={item} kind={kind} server={server} change={change} />
      ) : (
        <Empty>
          {lists === "loading"
            ? `Listing ${lower}…`
            : lists === "error"
              ? kind === "Tools"
                ? "Tools unavailable."
                : `The ${lower} list is unavailable.`
              : `This server has no ${lower}.`}
        </Empty>
      )}
    </div>
  );
}

const logIcons = { Sent: "arrow-up", Received: "chevron-down", Closed: "plug", Stderr: "terminal-window" };
function Log({ server }: { server: Draft }) {
  if (!server.log.length) return <Empty>Messages between the panel and the server appear here.</Empty>;
  return (
    <section className="mcp-log mcp-scroll" aria-label="Protocol log">
      {server.log.map((row) => {
        const line = (
          <>
            <Icon name={logIcons[row.direction]} />
            <span>{row.label}</span>
            {row.failed && <small>error</small>}
            <code>{row.rpc && "#" + row.rpc}</code>
            <time>{row.time}</time>
          </>
        );
        return row.payload ? (
          <details key={row.key}>
            <summary>{line}</summary>
            <pre>{json(row.payload)}</pre>
          </details>
        ) : (
          <div key={row.key} className="mcp-log-row">
            {line}
          </div>
        );
      })}
    </section>
  );
}

function Address({ server, disabled, change }: { server: Draft; disabled: boolean; change: (patch: Partial<Draft>) => void }) {
  const stdio = server.transport === "STDIO";
  const edit = useEdit("", (value) => change(stdio ? { command: value } : { url: value }));
  return (
    <PanelBarField
      aria-label={stdio ? "Replace command" : "Replace URL"}
      placeholder={target(server) || (stdio ? "Command" : "URL")}
      data-saved={!!target(server) || undefined}
      autoComplete="off"
      disabled={disabled}
      {...edit}
    />
  );
}

function WorkspacePanel({ project }: { project: string }) {
  const [workspace, setWorkspace] = useState(() => initialWorkspace(project));
  const status = useChoice(connectionChoice);
  const lists = useChoice(listsChoice);
  const requested = useChoice(sectionChoice) as Section;
  const [chosen, setChosen] = useState<Partial<Record<Catalog, Entry>>>({});
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);
  const { servers, selected } = workspace;
  const server = servers.find((s) => s.id === selected) ?? servers[0]!;
  const live = status === "connected";
  const opening = status === "connecting";
  const blocked = status === "no host";

  /** Edits the newest workspace, since a connect or a call answers later. */
  const latest = useRef(workspace);
  latest.current = workspace;
  function save(next: Workspace) {
    latest.current = next;
    projects.set(project, next);
    setWorkspace(next);
  }
  function change(patch: Partial<Draft>) {
    save({
      ...latest.current,
      servers: latest.current.servers.map((s) => (s.id === server.id ? { ...s, ...patch } : s)),
    });
  }
  const setStatus = (next: string) => {
    clearTimeout(timer.current);
    writeChoice(connectionChoice, next);
  };
  function switchServer(next: Draft[], id: string) {
    save({
      servers: next.map((s) => (s.id === server.id ? { ...s, connected: live } : s)),
      selected: id,
    });
    setStatus(id === server.id ? status : next.find((s) => s.id === id)?.connected ? "connected" : "not connected");
    setChosen({});
  }
  const add = (s: Draft) => switchServer([...servers, s], s.id);
  function toggle() {
    if (blocked) return;
    const closed = { key: fixtureId(), time: new Date().toISOString().slice(11, 23), direction: "Closed", label: "Connection closed" } as const;
    if (live || opening) {
      if (live) change({ error: "", calls: {}, log: [...server.log, closed] });
      return setStatus("not connected");
    }
    const stdio = server.transport === "STDIO";
    setStatus("connecting");
    timer.current = window.setTimeout(() => {
      if (target(server) === (stdio ? demoCommand : demoUrl)) {
        change({ ...record(latest.current.servers.find((s) => s.id === server.id)!, handshake(stdio)), error: "" });
        return setStatus("connected");
      }
      change({
        error: !target(server)
          ? stdio
            ? "This server has no command."
            : "This server has no URL."
          : `Could not connect to ${target(server)}: ${stdio ? "the command was not found" : "connection refused"}`,
      });
      setStatus("error");
    }, 900);
  }

  const offered = (kind: Section) => !live || lists !== "tools only" || (kind !== "Resources" && kind !== "Prompts");
  const count = (kind: Section) =>
    kind === "Log"
      ? server.log.length
      : kind === "Server" || !live || lists === "loading" || lists === "error"
        ? undefined
        : lists === "empty"
          ? 0
          : catalog[kind].length;
  const tabs = sections.filter(offered).map((id) => ({ id, count: count(id) }));
  const tab = offered(requested) ? requested : "Log";

  const serverEntries: MenuEntry[] = [
    ...servers.map((s) => ({
      label: label(s),
      hint: s.transport,
      checked: s === server,
      disabled: opening,
      run: () => switchServer(servers, s.id),
    })),
    ...(servers.some((s) => s.id === "project:orbit")
      ? []
      : [
          { heading: "From .mcp.json" },
          {
            label: "Orbit CLI",
            hint: "STDIO",
            disabled: opening,
            run: () => add({ ...draft("Orbit CLI", "STDIO"), id: "project:orbit", command: demoCommand }),
          },
        ]),
    "separator",
    { label: "New server", disabled: opening, run: () => add(draft("", "STDIO")) },
    {
      label: "Duplicate",
      disabled: opening,
      run: () =>
        add({
          ...draft(label(server) + " copy", server.transport, server.url),
          command: server.command,
          cwd: server.cwd,
          env: server.env.map((row) => ({ ...row })),
          headers: server.headers.map((row) => ({ ...row })),
        }),
    },
    {
      label: "Delete",
      disabled: opening,
      run: () => {
        const at = servers.indexOf(server);
        const remaining = servers.filter((s) => s !== server);
        if (!remaining.length) remaining.push(draft("", "STDIO"));
        switchServer(remaining, remaining[Math.min(at, remaining.length - 1)]!.id);
      },
    },
  ];
  const problem = blocked
    ? "Waiting for the Conn host. Open this panel in Conn to use MCP servers."
    : status === "error"
      ? server.error || `Could not connect to ${target(server) || "the server"}: connection refused`
      : "";
  return (
    <section
      className="mcp-lab"
      aria-label="MCP Client"
      onKeyDown={(e) => {
        if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && !live) {
          e.preventDefault();
          toggle();
        }
      }}
    >
      <PanelBar label="MCP toolbar">
        <PanelBarGroup>
          <Menu label="Servers" align="start" entries={serverEntries}>
            {(opener) => <PanelBarButton icon="list" label="Servers" {...opener} />}
          </Menu>
        </PanelBarGroup>
        <PanelBarGroup wide>
        <Menu
          label="Transport"
          align="start"
          entries={(Object.keys(transports) as Transport[]).map((transport) => ({
            label: transport,
            hint: transports[transport],
            checked: transport === server.transport,
            run: () => change({ transport }),
          }))}
        >
          {(opener) => (
            <PanelBarButton className="mcp-transport" label={"Transport: " + server.transport} caret disabled={opening} {...opener}>
              {server.transport}
            </PanelBarButton>
          )}
        </Menu>
        <PanelBarDivider />
        <Address key={server.id + server.transport} server={server} disabled={opening} change={change} />
        </PanelBarGroup>
        <PanelBarGroup>
          {live && (
            <PanelBarButton
              icon="refresh"
              label="Reload tools, resources and prompts"
              onClick={() => change(record(server, listings()))}
            />
          )}
          <PanelBarButton
            className="mcp-connect"
            icon={opening ? "spinner" : "plug"}
            label={live ? "Disconnect" : opening ? "Cancel" : "Connect"}
            data-live={live || undefined}
            aria-busy={opening || undefined}
            disabled={blocked}
            onClick={toggle}
          />
        </PanelBarGroup>
      </PanelBar>
      {problem && <Notice>{problem}</Notice>}
      {status === "session replaced" && (
        <div className="mcp-notice" role="status" data-quiet>
          The host replaced this server's session. Connect again to use it.
        </div>
      )}
      <PanelBar line label="Section toolbar">
        <PanelBarTabs underline label="MCP sections" tabs={tabs} active={tab} onPick={(next) => writeChoice(sectionChoice, next)} />
        <PanelBarSpacer />
        {tab === "Log" && server.log.length > 0 ? (
          <PanelBarGroup>
            <PanelBarButton label="Clear log" icon="clean" onClick={() => change({ log: [] })} />
          </PanelBarGroup>
        ) : live ? (
          <PanelBarText className="mcp-connected">{serverInfo.title}</PanelBarText>
        ) : null}
      </PanelBar>
      {tab === "Server" ? (
        <ServerView key={server.id} server={server} live={live} change={change} />
      ) : tab === "Log" ? (
        <Log server={server} />
      ) : live ? (
        <CatalogView
          key={server.id + tab}
          kind={tab}
          lists={lists}
          chosen={chosen[tab]}
          select={(item) => setChosen({ ...chosen, [tab]: item })}
          server={server}
          change={change}
        />
      ) : (
        <Empty>{opening ? "Connecting…" : `Connect to the server to see its ${tab.toLowerCase()}.`}</Empty>
      )}
    </section>
  );
}
export function McpPanel() {
  const project = useContext(LabProjectContext);
  return <WorkspacePanel key={project} project={project} />;
}
