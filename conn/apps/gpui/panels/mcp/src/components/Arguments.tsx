import { useEffect, useId, useLayoutEffect, useRef, type ReactNode } from "react";

import type { McpField, McpFieldType } from "@/schema";
import { Checkbox, Pill, type Tone } from "./Chrome";
import { Icon } from "./Icon";
import { TextBox } from "./JsonCode";
import { Menu } from "./Menu";

/** An argument of a tool, or of a prompt or template, whose arguments are all text. */
export type ArgumentField = Pick<McpField, "name" | "fieldType" | "required"> & {
  readonly description?: string | null;
  readonly options?: readonly string[];
};

/** A type has the colour such a value has in the result. */
const typeTones: Record<McpFieldType, Tone> = {
  string: "string",
  number: "number",
  integer: "number",
  boolean: "number",
  enum: "choice",
  json: "object",
};

/** The asterisk is read as the word. */
const FieldName = ({ field, requiredId }: { field: ArgumentField; requiredId?: string }) => (
  <span>
    <code>{field.name}</code>
    {field.required && (
      <>
        <span className="mcp-required" aria-hidden="true">
          *
        </span>
        <span className="mcp-sr-only" id={requiredId}>
          required
        </span>
      </>
    )}
  </span>
);

/** The Overview's Arguments; tools and prompts share it. */
export function FieldsList({
  fields,
}: {
  fields: readonly (ArgumentField & { readonly examples?: readonly string[] })[];
}) {
  const id = useId();
  return (
    <section aria-labelledby={id}>
      <h3 className="mcp-part-name" id={id}>
        Arguments <small>{fields.length}</small>
      </h3>
      {fields.map((field) => (
        <div className="mcp-field" key={field.name}>
          <span className="mcp-field-name">
            <FieldName field={field} />
            <Pill tone={typeTones[field.fieldType]}>{field.fieldType}</Pill>
          </span>
          {field.description && <span>{field.description}</span>}
          {!!field.options?.length && <code>{field.options.join(" | ")}</code>}
          {!!field.examples?.length && (
            <span className="mcp-field-examples">
              {field.examples.length === 1 ? "Example" : "Examples"}{" "}
              <code>{field.examples.join(", ")}</code>
            </span>
          )}
        </div>
      ))}
    </section>
  );
}

/**
 * One argument: its label, with its type, over its input. A checkbox stands before its label instead.
 * What is wrong with it stands under it.
 */
export function Argument({
  field,
  value,
  error,
  warning,
  onChange,
}: {
  field: ArgumentField;
  value: string;
  error?: string;
  warning?: ReactNode;
  onChange: (value: string) => void;
}) {
  const id = useId();
  const { name, fieldType, required, description, options = [] } = field;
  const choice = fieldType === "enum";
  const props = {
    id,
    "aria-label": name,
    "aria-invalid": !!error || undefined,
    // A button cannot be required, so a choice says it with its description
    "aria-required": (!choice && required) || undefined,
    "aria-describedby":
      [
        choice && required && id + "-required",
        description && id + "-description",
        error && id + "-error",
      ]
        .filter(Boolean)
        .join(" ") || undefined,
  };
  let input: ReactNode;
  switch (fieldType) {
    case "boolean":
      input = (
        <Checkbox
          {...props}
          checked={value === "true"}
          onChange={(e) => onChange(String(e.target.checked))}
        />
      );
      break;
    case "enum":
      input = (
        <Menu
          label={name}
          entries={[
            { label: "Choose…", checked: value === "", run: () => onChange("") },
            ...options.map((option) => ({
              label: option,
              checked: option !== "" && option === value,
              run: () => onChange(option),
            })),
          ]}
        >
          {(opener) => (
            <button
              type="button"
              className="text-line mcp-choice"
              {...props}
              {...opener}
              data-empty={!value || undefined}
              onKeyDown={(e) => {
                if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
                e.preventDefault();
                e.currentTarget.click();
              }}
            >
              <span>{value || "Choose…"}</span>
              <Icon name="chevron-down" />
            </button>
          )}
        </Menu>
      );
      break;
    case "json":
      input = (
        <TextBox
          {...props}
          placeholder="{}"
          value={value}
          onChange={(e) => onChange(e.target.value)}
        />
      );
      break;
    default:
      input = (
        <input
          type="text"
          className="text-line"
          autoComplete="off"
          spellCheck={false}
          inputMode={fieldType === "string" ? undefined : "decimal"}
          {...props}
          value={value}
          onChange={(e) => onChange(e.target.value)}
        />
      );
  }
  const box = fieldType === "boolean";
  return (
    <div className="mcp-argument" data-invalid={!!error || undefined}>
      <label
        className="mcp-argument-label"
        htmlFor={id}
        data-tip={[fieldType, required && "required", description].filter(Boolean).join(" · ")}
        // It would press the button of a choice, which opens its menu
        onClick={(e) => {
          if (!choice) return;
          e.preventDefault();
          e.currentTarget.control?.focus();
        }}
      >
        {box && input}
        <span className="mcp-argument-name">
          <FieldName field={field} requiredId={id + "-required"} />
          <small>{fieldType}</small>
        </span>
      </label>
      {!box && input}
      {description && (
        <span id={id + "-description"} className="mcp-sr-only">
          {description}
        </span>
      )}
      {error && (
        <p id={id + "-error"} role="alert">
          {error}
        </p>
      )}
      {warning && <small className="mcp-field-warning">{warning}</small>}
    </div>
  );
}

/** A form's arguments. They scroll in its place, and fade out at its bottom while there are more. */
export function Arguments({ children }: { children: ReactNode }) {
  const list = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const area = list.current!.parentElement!;
    const sync = () =>
      area.toggleAttribute(
        "data-fade-bottom",
        area.scrollHeight - area.clientHeight - area.scrollTop > 0.5,
      );
    sync();
    area.addEventListener("scroll", sync, { passive: true });
    const observer = new ResizeObserver(sync);
    observer.observe(area);
    observer.observe(list.current!);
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

/** What the play button in the item's bar submits. What is `wrong` scrolls into view. */
export function CallForm({
  id,
  wrong,
  onRun,
  children,
}: {
  id: string;
  wrong?: string | null;
  onRun: () => void;
  children: ReactNode;
}) {
  const form = useRef<HTMLFormElement>(null);
  useEffect(() => {
    if (!wrong) return;
    const place = form.current!.querySelector("[data-invalid], .mcp-notice");
    place?.scrollIntoView({ block: "nearest" });
  }, [wrong]);
  return (
    <form
      id={id}
      ref={form}
      className="mcp-call"
      onSubmit={(e) => {
        e.preventDefault();
        onRun();
      }}
    >
      <div className="mcp-call-body">{children}</div>
    </form>
  );
}
