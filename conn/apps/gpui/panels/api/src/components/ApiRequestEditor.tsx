import { type ComponentProps, type ReactNode, useMemo, useRef } from "react";

import {
  BarButton,
  BarFigures,
  BarGroup,
  EmptyNote,
  SectionTabs,
  TextLine,
} from "@/components/chrome";
import { TextBox } from "@/components/CodeText";
import { NameValueRows, type NameValueRowsHandle } from "@/components/NameValueRows";
import {
  Menu,
  MenuItem,
  MenuPopup,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
} from "@/components/ui/menu";
import { Tooltip } from "@/components/ui/tooltip";
import { formatRequestBody } from "@/lib/jsonFormat";
import { formBody, formRows, requestBody, sendsNoBody } from "@/lib/requestBody";
import { contentType, textLanguage } from "@/lib/syntax";
import { formatBytes } from "@/lib/utils";
import type { ApiRequestDraft, AuthConfig, AuthType, BodyMode, KeyValueRow } from "@/types";

export type EditorTab = "headers" | "body" | "params" | "auth";

const BODY_PLACEHOLDER = '{\n  "name": "value"\n}';

const BODY_MODES: ReadonlyArray<{ readonly id: BodyMode; readonly label: string }> = [
  { id: "json", label: "JSON" },
  { id: "raw", label: "Raw" },
  { id: "form", label: "Form" },
  { id: "none", label: "None" },
];

const AUTH_TYPES: ReadonlyArray<{ readonly id: AuthType; readonly label: string }> = [
  { id: "none", label: "No auth" },
  { id: "bearer", label: "Bearer token" },
  { id: "basic", label: "Basic auth" },
  { id: "apikey", label: "API key" },
];

function AuthField({ label, ...props }: ComponentProps<typeof TextLine> & { label: string }) {
  return (
    <label className="flex min-w-[120px] flex-1 flex-col gap-1">
      <span className="text-xs leading-5 text-muted-foreground">{label}</span>
      <TextLine {...props} />
    </label>
  );
}

function AuthEditor({
  auth,
  onChange,
}: {
  auth: AuthConfig;
  onChange: (auth: AuthConfig) => void;
}) {
  const patch = (next: Partial<AuthConfig>) => onChange({ ...auth, ...next });
  if (auth.type === "none") {
    return <EmptyNote>The request sends no Authorization header of its own.</EmptyNote>;
  }
  return (
    <div className="flex shrink-0 flex-wrap gap-3 px-2 pt-2">
      {auth.type === "bearer" ? (
        <AuthField
          label="Token"
          value={auth.token}
          onChange={(event) => patch({ token: event.target.value })}
          placeholder="Bearer token"
        />
      ) : auth.type === "basic" ? (
        <>
          <AuthField
            label="Username"
            value={auth.username}
            onChange={(event) => patch({ username: event.target.value })}
          />
          <AuthField
            label="Password"
            type="password"
            value={auth.password}
            onChange={(event) => patch({ password: event.target.value })}
          />
        </>
      ) : (
        <>
          <AuthField
            label="Key"
            value={auth.apiKeyName}
            onChange={(event) => patch({ apiKeyName: event.target.value })}
            placeholder="X-API-Key"
          />
          <AuthField
            label="Value"
            value={auth.apiKeyValue}
            onChange={(event) => patch({ apiKeyValue: event.target.value })}
          />
        </>
      )}
    </div>
  );
}

/** A choice at the end of the tabs, in a container of its own. */
function OptionMenu<T extends string>({
  label,
  value,
  options,
  onChange,
  children,
}: {
  label: string;
  value: T;
  options: ReadonlyArray<{ readonly id: T; readonly label: string }>;
  onChange: (value: T) => void;
  children?: ReactNode;
}) {
  return (
    <BarGroup>
      <Menu>
        <MenuTrigger render={<BarButton caret aria-label={label} />}>
          {options.find((option) => option.id === value)?.label ?? value}
        </MenuTrigger>
        <MenuPopup align="end">
          <MenuRadioGroup value={value} onValueChange={(next) => onChange(next as T)}>
            {options.map((option) => (
              <MenuRadioItem key={option.id} value={option.id}>
                {option.label}
              </MenuRadioItem>
            ))}
          </MenuRadioGroup>
          {children}
        </MenuPopup>
      </Menu>
    </BarGroup>
  );
}

export function ApiRequestEditor({
  request,
  onChange,
  onParamsChange,
  tab,
  setTab,
}: {
  request: ApiRequestDraft;
  tab: EditorTab;
  setTab: (tab: EditorTab) => void;
  onChange: (patch: Partial<ApiRequestDraft>) => void;
  onParamsChange: (params: readonly KeyValueRow[]) => void;
}) {
  const activeCount = (rows: readonly KeyValueRow[]) =>
    rows.filter((row) => row.enabled && row.name.trim() !== "").length;
  const bodyless = sendsNoBody(request.method);
  const body = requestBody(request);
  const bytes = useMemo(() => (body === null ? 0 : new TextEncoder().encode(body).length), [body]);
  const list = useRef<NameValueRowsHandle>(null);

  const formatJson = () => {
    const formatted = formatRequestBody(request.body);
    if (formatted !== request.body) onChange({ body: formatted });
  };

  /** What the open tab lists, if it is a list. */
  const rows: Omit<ComponentProps<typeof NameValueRows>, "ref"> | null =
    tab === "headers"
      ? {
          rows: request.headers,
          noun: "header",
          empty: "The request sends no headers of its own.",
          onChange: (headers) => onChange({ headers }),
        }
      : tab === "params"
        ? {
            rows: request.params,
            noun: "param",
            empty: "The address has no parameters.",
            onChange: onParamsChange,
          }
        : tab === "body" && !bodyless && request.bodyMode === "form"
          ? {
              rows: formRows(request),
              noun: "field",
              empty: "The form has no fields.",
              multiline: true,
              onChange: (form) => onChange({ form, body: formBody(form) }),
            }
          : null;

  return (
    <div className="flex max-h-[45%] w-full shrink-0 flex-col pb-1">
      <SectionTabs
        label="Request"
        value={tab}
        onChange={setTab}
        tabs={[
          { id: "headers", label: "Headers", count: activeCount(request.headers) },
          { id: "body", label: "Body" },
          ...(tab === "params"
            ? [{ id: tab, label: "Params", count: activeCount(request.params) }]
            : []),
          ...(tab === "auth" ? [{ id: tab, label: "Auth" }] : []),
        ]}
      >
        <BarFigures>{tab === "body" && bytes > 0 ? [formatBytes(bytes)] : []}</BarFigures>
        {rows ? (
          <BarGroup>
            <Tooltip
              label={`Add ${rows.noun}`}
              render={
                <BarButton
                  icon="add"
                  aria-label={`Add ${rows.noun}`}
                  onClick={() => list.current?.add()}
                />
              }
            />
          </BarGroup>
        ) : null}
        {tab === "body" && !bodyless ? (
          <OptionMenu
            label="Body format"
            value={request.bodyMode}
            options={BODY_MODES}
            onChange={(bodyMode) => onChange({ bodyMode })}
          >
            {request.bodyMode === "json" ? (
              <>
                <MenuSeparator />
                <MenuItem disabled={request.body.trim() === ""} onClick={formatJson}>
                  Format JSON
                </MenuItem>
              </>
            ) : null}
          </OptionMenu>
        ) : null}
        {tab === "auth" ? (
          <OptionMenu
            label="Auth type"
            value={request.auth.type}
            options={AUTH_TYPES}
            onChange={(type) => onChange({ auth: { ...request.auth, type } })}
          >
            {request.auth.type === "apikey" ? (
              <>
                <MenuSeparator />
                <MenuRadioGroup
                  value={request.auth.apiKeyIn}
                  onValueChange={(apiKeyIn) =>
                    onChange({
                      auth: { ...request.auth, apiKeyIn: apiKeyIn as "header" | "query" },
                    })
                  }
                >
                  <MenuRadioItem value="header">Send as header</MenuRadioItem>
                  <MenuRadioItem value="query">Send as query param</MenuRadioItem>
                </MenuRadioGroup>
              </>
            ) : null}
          </OptionMenu>
        ) : null}
      </SectionTabs>

      {/* The last pixel is for the line around what has the focus. No scrollbar: it would take the
          containers out of line with the bar's. */}
      <div className="-mb-px flex min-h-0 flex-col overflow-y-auto p-1 pb-px [scrollbar-width:none]">
        {rows ? (
          <NameValueRows key={rows.noun} ref={list} {...rows} />
        ) : tab === "auth" ? (
          <AuthEditor auth={request.auth} onChange={(auth) => onChange({ auth })} />
        ) : bodyless ? (
          <EmptyNote>{request.method} requests send no body.</EmptyNote>
        ) : request.bodyMode === "none" ? (
          <EmptyNote>The request sends no body.</EmptyNote>
        ) : (
          <TextBox
            language={
              request.bodyMode === "json"
                ? textLanguage("json", request.body)
                : textLanguage(
                    contentType(request.headers.filter((header) => header.enabled)),
                    request.body,
                  )
            }
            value={request.body}
            onChange={(event) => onChange({ body: event.target.value })}
            placeholder={BODY_PLACEHOLDER}
            aria-label="Request body"
          />
        )}
      </div>
    </div>
  );
}
