import { useId, useMemo, useEffect, type ReactNode } from "react";

import { ResponseView } from "./ResponseView";
import { fieldsFromSchema, getOwn, prettyJson, type McpField } from "@/schema";
import { selectedToolOf, useMcpPanelStore } from "@/store";
import type { McpTool } from "@/types";

import { Empty, FieldLabel, FieldsList, Rail, Tabs, Tool } from "./Chrome";
import { Icon } from "./Icon";
import { JsonCode } from "./JsonCode";
import { record } from "@/catalog";

function Notice({ children }: { children: ReactNode }) {
  return (
    <p role="alert" className="mcp-notice">
      {children}
    </p>
  );
}

function FieldInput({
  field,
  value,
  onChange,
}: {
  field: McpField;
  value: string;
  onChange: (v: string) => void;
}) {
  const descId = useId();
  const described = field.description ? descId : undefined;
  let input: ReactNode;
  switch (field.fieldType) {
    case "boolean":
      input = (
        <input
          type="checkbox"
          aria-label={field.name}
          aria-describedby={described}
          checked={value === "true"}
          onChange={(e) => onChange(String(e.target.checked))}
        />
      );
      break;
    case "enum":
      input = (
        <select
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          onChange={(e) => onChange(e.target.value)}
        >
          <option value="">Choose…</option>
          {field.options.map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </select>
      );
      break;
    case "json":
      input = (
        <textarea
          rows={3}
          placeholder="{}"
          spellCheck={false}
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          onChange={(e) => onChange(e.target.value)}
        />
      );
      break;
    default:
      input = (
        <input
          inputMode={field.fieldType === "string" ? undefined : "decimal"}
          spellCheck={false}
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          aria-required={field.required}
          onChange={(e) => onChange(e.target.value)}
        />
      );
  }
  return (
    <label>
      <FieldLabel
        name={field.name}
        type={field.fieldType}
        required={field.required}
        description={field.description}
        descriptionId={descId}
      />
      {input}
      {field.defaultDropped && (
        <small className="mcp-field-warning">
          Its default holds a number this page cannot send exactly, so none is filled in.
        </small>
      )}
    </label>
  );
}

function InvokeSection() {
  const state = useMcpPanelStore();
  const tool = selectedToolOf(state);
  const fields = useMemo(() => fieldsFromSchema(tool?.inputSchema), [tool]);
  const jsonId = useId();

  if (state.connection.status !== "connected" || !tool) return null;
  const running = state.invocation.status === "running";

  return (
    <form
      className="mcp-call"
      onSubmit={(e) => {
        e.preventDefault();
        void state.invoke();
      }}
    >
      <div className="mcp-call-toolbar">
        <code>{tool.name}</code>
        <span className="mcp-call-actions">
          <Tool
            className="mcp-editor-mode"
            icon="code"
            pressed={state.mode === "json"}
            label={state.mode === "form" ? "Edit arguments as JSON" : "Edit arguments as a form"}
            onClick={() => state.setMode(state.mode === "form" ? "json" : "form")}
          />
          <button type="submit" className="mcp-action" disabled={running}>
            <Icon name="play" />
            {running ? "Calling…" : "Call"}
          </button>
        </span>
      </div>
      {state.mode === "form" ? (
        fields.length === 0 ? (
          <p>This tool takes no arguments.</p>
        ) : (
          <div className="mcp-fields-form">
            {fields.map((field) => (
              <FieldInput
                key={field.name}
                field={field}
                value={getOwn(state.formValues, field.name) ?? ""}
                onChange={(value) => state.setFormValue(field.name, value)}
              />
            ))}
          </div>
        )
      ) : (
        <div className="mcp-json-editor">
          <label htmlFor={jsonId}>Arguments (JSON object)</label>
          <textarea
            id={jsonId}
            rows={8}
            spellCheck={false}
            value={state.jsonText}
            onChange={(e) => state.setJsonText(e.target.value)}
          />
          {tool.inputSchema !== undefined && (
            <details className="mcp-input-examples">
              <summary>Input schema</summary>
              <pre>
                <JsonCode code={prettyJson(tool.inputSchema)} />
              </pre>
            </details>
          )}
        </div>
      )}
      {state.editorNote && (
        <p role="status" className="mcp-field-warning">
          {state.editorNote}
        </p>
      )}
      {Object.entries(state.heldDrafts).map(([name, text]) => (
        <div key={name} className="mcp-held">
          <span>
            Unfinished <code>{name}</code>, kept aside as typed (enter a valid value or discard
            it):
          </span>
          <pre>{text}</pre>
          <button type="button" className="mcp-action" onClick={() => state.discardHeld(name)}>
            Discard {name}
          </button>
        </div>
      ))}
      {state.argumentError && <Notice>{state.argumentError}</Notice>}
    </form>
  );
}

function ResultSection() {
  const invocation = useMcpPanelStore((s) => s.invocation);
  if (invocation.status === "idle") return <Empty>Call the tool to see its result.</Empty>;
  if (invocation.status === "running") return <Empty>Running…</Empty>;
  if (invocation.status === "error") return <Notice>{invocation.error}</Notice>;
  return (
    <ResponseView
      value={invocation.raw}
      rawReply={invocation.rawReply}
      durationMs={invocation.durationMs}
    />
  );
}

const HINTS = [
  ["readOnlyHint", "read-only", "Reads data without making changes."],
  ["destructiveHint", "destructive", "May remove or overwrite data."],
  ["idempotentHint", "idempotent", "Repeating the same call has no additional effect."],
  ["openWorldHint", "open world", "May interact with external systems."],
] as const;

/** Distinct example values as compact JSON, in schema order. */
function examplesOf(value: unknown): string[] {
  return Array.isArray(value)
    ? Array.from(new Set(value.map((v: unknown) => JSON.stringify(v) ?? String(v))))
    : [];
}

function Overview({ tool }: { tool: McpTool }) {
  const hints = tool.annotations ?? {};
  const fields = fieldsFromSchema(tool.inputSchema);
  const schema = record(tool.inputSchema) ? tool.inputSchema : {};
  const props = record(schema.properties) ? schema.properties : {};
  const examples = Array.isArray(schema.examples)
    ? Array.from(new Set(schema.examples.map(prettyJson)))
    : [];
  const title = tool.title || hints.title;
  return (
    <div className="mcp-info mcp-scroll">
      <div className="mcp-item-summary">
        <div className="mcp-item-title">
          <strong>{title || tool.name}</strong>
          {title && <code>{tool.name}</code>}
          {HINTS.map(
            ([hint, label, description]) =>
              hints[hint] === true && (
                <span className="mcp-hint" data-hint={hint} data-tip={description} key={hint}>
                  {label}
                </span>
              ),
          )}
        </div>
        {tool.description && <p>{tool.description}</p>}
      </div>
      {!!fields.length && (
        <FieldsList
          fields={fields.map((f) => {
            const prop = props[f.name];
            return {
              name: f.name,
              type: f.fieldType,
              required: f.required,
              description: f.description,
              options: f.options,
              examples: record(prop) ? examplesOf(prop.examples) : [],
            };
          })}
        />
      )}
      {!!examples.length && (
        <details className="mcp-input-examples">
          <summary>Example inputs ({examples.length})</summary>
          {examples.map((v) => (
            <pre key={v}>
              <JsonCode code={v} />
            </pre>
          ))}
        </details>
      )}
    </div>
  );
}
export function Tools({ play, setPlay }: { play: boolean; setPlay: (v: boolean) => void }) {
  const s = useMcpPanelStore();
  const items = s.tools.status === "ready" ? s.tools.value : [];
  const tool = selectedToolOf(s);
  const first = items[0]?.name;
  const { selectedTool, selectTool } = s;
  useEffect(() => {
    if (!selectedTool && first) selectTool(first);
  }, [first, selectedTool, selectTool]);
  return (
    <div className="mcp-catalog">
      <Rail
        kind="Tools"
        items={items.map((t) => ({
          id: t.name,
          label: t.title || t.annotations?.title || t.name,
          detail: t.description,
        }))}
        selected={s.selectedTool}
        select={s.selectTool}
        error={s.tools.status === "error" ? s.tools.error : undefined}
        loading={s.tools.status === "loading"}
      />
      {tool ? (
        <section className="mcp-item">
          <Tabs
            label="Item detail"
            items={[{ id: "Overview" }, { id: "Playground" }]}
            active={play ? "Playground" : "Overview"}
            onSelect={(t) => setPlay(t === "Playground")}
          />
          {play ? (
            <>
              <InvokeSection />
              <ResultSection key={s.invocation.status === "idle" ? "idle" : s.invocation.id} />
            </>
          ) : (
            <Overview tool={tool} />
          )}
        </section>
      ) : (
        <Empty>
          {s.tools.status === "ready"
            ? "This server has no tools."
            : s.tools.status === "loading"
              ? "Listing tools…"
              : "Tools unavailable."}
        </Empty>
      )}
    </div>
  );
}
