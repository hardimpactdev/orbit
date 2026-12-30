import { useEffect, useId, useMemo, useState } from "react";

import { record } from "@/catalog";
import {
  argumentsFromFields,
  fieldsFromSchema,
  getOwn,
  prettyJson,
  schemaNeedsJson,
} from "@/schema";
import { selectedToolOf, useMcpPanelStore } from "@/store";
import type { McpTool } from "@/types";

import { Argument, Arguments, CallForm, FieldsList } from "./Arguments";
import {
  Bar,
  BarButton,
  BarGroup,
  BarSpacer,
  Empty,
  Notice,
  Pill,
  Play,
  Rail,
  Tabs,
  type Tone,
} from "./Chrome";
import { Icon } from "./Icon";
import { JsonCode, TextBox } from "./JsonCode";
import { ResponseView } from "./ResponseView";

const NO_ARGUMENTS = "This tool takes no arguments.";
const ONLY_JSON = "This tool's arguments can only be edited as JSON.";

function Playground({ tool, form }: { tool: McpTool; form: string }) {
  const state = useMcpPanelStore();
  const fields = useMemo(() => fieldsFromSchema(tool.inputSchema), [tool]);
  const error = state.argumentError;
  /** The argument the error is about; else it stands under all of them. */
  const wrong =
    error && state.mode === "form"
      ? fields.find((field) => {
          const one = argumentsFromFields([field], state.formValues);
          return !one.ok && one.error === error;
        })
      : undefined;
  return (
    <CallForm id={form} wrong={error} onRun={() => void state.invoke()}>
      {state.mode === "json" ? (
        <>
          <TextBox
            aria-label="Arguments (JSON object)"
            value={state.jsonText}
            onChange={(e) => state.setJsonText(e.target.value)}
          />
          {error && <Notice>{error}</Notice>}
          {tool.inputSchema !== undefined && (
            <details className="mcp-input-examples">
              <summary>Input schema</summary>
              <pre>
                <JsonCode code={prettyJson(tool.inputSchema)} />
              </pre>
            </details>
          )}
        </>
      ) : (
        <>
          {fields.length === 0 ? (
            <p className="mcp-no-arguments">{NO_ARGUMENTS}</p>
          ) : (
            <Arguments>
              {fields.map((field) => (
                <Argument
                  key={field.name}
                  field={field}
                  value={getOwn(state.formValues, field.name) ?? ""}
                  error={field === wrong ? error! : undefined}
                  warning={
                    field.defaultDropped &&
                    "Its default holds a number this page cannot send exactly, so none is filled in."
                  }
                  onChange={(value) => state.setFormValue(field.name, value)}
                />
              ))}
            </Arguments>
          )}
          {error && !wrong && <Notice>{error}</Notice>}
        </>
      )}
      {state.editorNote && (
        <p role="status" className="mcp-field-warning">
          {state.editorNote}
        </p>
      )}
      {Object.entries(state.heldDrafts).map(([name, text]) => (
        <div key={name} className="mcp-held">
          <span>
            Unfinished <code>{name}</code>, kept aside as typed (enter a valid value or discard it):
          </span>
          <pre>{text}</pre>
          <button type="button" className="mcp-action" onClick={() => state.discardHeld(name)}>
            Discard {name}
          </button>
        </div>
      ))}
    </CallForm>
  );
}

function ToolResult() {
  const invocation = useMcpPanelStore((s) => s.invocation);
  if (invocation.status === "done")
    return (
      <ResponseView
        value={invocation.raw}
        rawReply={invocation.rawReply}
        durationMs={invocation.durationMs}
      />
    );
  return (
    <ResponseView failed={invocation.status === "error"}>
      {invocation.status === "error" ? (
        <Notice>{invocation.error}</Notice>
      ) : (
        <Empty>
          {invocation.status === "running" ? "Running…" : "Call the tool to see its result."}
        </Empty>
      )}
    </ResponseView>
  );
}

const HINTS: readonly [
  "readOnlyHint" | "destructiveHint" | "idempotentHint" | "openWorldHint",
  string,
  string,
  Tone,
][] = [
  ["readOnlyHint", "read-only", "Reads data without making changes.", "success"],
  ["destructiveHint", "destructive", "May remove or overwrite data.", "warning"],
  ["idempotentHint", "idempotent", "Repeating the same call has no additional effect.", "neutral"],
  ["openWorldHint", "open world", "May interact with external systems.", "neutral"],
];

/** Distinct example values as compact JSON, in schema order. */
function examplesOf(value: unknown): string[] {
  return Array.isArray(value)
    ? Array.from(new Set(value.map((v: unknown) => JSON.stringify(v) ?? String(v))))
    : [];
}

function Overview({
  tool,
  examplesOpen,
  setExamplesOpen,
}: {
  tool: McpTool;
  examplesOpen: boolean;
  setExamplesOpen: (open: boolean) => void;
}) {
  const hints = tool.annotations ?? {};
  const fields = fieldsFromSchema(tool.inputSchema);
  const schema = record(tool.inputSchema) ? tool.inputSchema : {};
  const props = record(schema.properties) ? schema.properties : {};
  const examples = Array.isArray(schema.examples)
    ? Array.from(new Set(schema.examples.map(prettyJson)))
    : [];
  const title = tool.title || hints.title;
  return (
    <div className="mcp-overview mcp-scroll">
      <div className="mcp-item-summary">
        <div className="mcp-item-title">
          <strong>{title || tool.name}</strong>
          {title && <code>{tool.name}</code>}
          {HINTS.map(
            ([hint, label, description, tone]) =>
              hints[hint] === true && (
                <Pill tone={tone} tip={description} key={hint}>
                  {label}
                </Pill>
              ),
          )}
        </div>
        {tool.description && <p>{tool.description}</p>}
      </div>
      {fields.length > 0 ? (
        <FieldsList
          fields={fields.map((field) => {
            const prop = props[field.name];
            return { ...field, examples: record(prop) ? examplesOf(prop.examples) : [] };
          })}
        />
      ) : (
        <p className="mcp-part-none">
          {schemaNeedsJson(tool.inputSchema) ? ONLY_JSON : NO_ARGUMENTS}
        </p>
      )}
      {examples.length > 0 && (
        <details open={examplesOpen} onToggle={(e) => setExamplesOpen(e.currentTarget.open)}>
          <summary className="mcp-part-name">
            Example inputs <small>{examples.length}</small>
            <Icon name="chevron-right" />
          </summary>
          {examples.map((example) => (
            <pre key={example}>
              <JsonCode code={example} />
            </pre>
          ))}
        </details>
      )}
    </div>
  );
}

/** A tool's name for people, in the list and on the play button. */
const labelOf = (tool: McpTool) => tool.title || tool.annotations?.title || tool.name;

export function Tools({ play, setPlay }: { play: boolean; setPlay: (v: boolean) => void }) {
  const s = useMcpPanelStore();
  const form = useId();
  /** The example inputs are open until they are closed, for every tool. */
  const [examplesOpen, setExamplesOpen] = useState(true);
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
          label: labelOf(t),
          detail: t.description,
        }))}
        selected={s.selectedTool}
        select={s.selectTool}
        error={s.tools.status === "error" ? s.tools.error : undefined}
        loading={s.tools.status === "loading"}
      />
      {tool ? (
        <section className="mcp-item">
          <Bar line underLine label="Item toolbar">
            <Tabs
              label="Item detail"
              items={[{ id: "Overview" }, { id: "Playground" }]}
              active={play ? "Playground" : "Overview"}
              onSelect={(t) => setPlay(t === "Playground")}
            />
            {play && (
              <>
                <BarSpacer />
                <BarGroup>
                  <BarButton
                    icon="code"
                    label={
                      s.mode === "form" ? "Edit arguments as JSON" : "Edit arguments as a form"
                    }
                    aria-pressed={s.mode === "json"}
                    onClick={() => s.setMode(s.mode === "form" ? "json" : "form")}
                  />
                </BarGroup>
                <Play
                  form={form}
                  label="Call tool"
                  item={labelOf(tool)}
                  running={s.invocation.status === "running" && "Calling…"}
                />
              </>
            )}
          </Bar>
          {play ? (
            <>
              <Playground tool={tool} form={form} />
              <ToolResult key={s.invocation.status === "idle" ? "idle" : s.invocation.id} />
            </>
          ) : (
            <Overview tool={tool} examplesOpen={examplesOpen} setExamplesOpen={setExamplesOpen} />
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
