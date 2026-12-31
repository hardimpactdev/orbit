// The API add-on (`apps/gpui/panels/api`): its request bar, editor and response, over the toolbar
// Conn docks under it. Sends are answered by `apiFixture.ts`.
import { useContext, useEffect, useMemo, useRef, useState } from "react";
import HighlightedCode from "../../../lab-ios/src/components/HighlightedCode";
import { Icon } from "./Icon";
import { type DraftStorage, DraftStorageContext, LabProjectContext } from "./LabProjectContext";
import { useLabChoice, writeChoice, type LabChoice } from "./labState";
import { Menu, type MenuEntry } from "./Menu";
import { NameValueRows, type NameValueRowsHandle } from "./NameValueRows";
import {
  PanelBar,
  PanelBarButton,
  PanelBarField,
  PanelBarFigures,
  PanelBarDivider,
  PanelBarGroup,
  PanelBarPlay,
  PanelBarSpacer,
  PanelBarTabs,
} from "./PanelBar";
import {
  API_METHODS,
  type ApiAuth,
  type ApiHeaderRow,
  type ApiRequestDraft,
  type ApiResponse,
  apiRequestLabel,
  type BodyMode,
  formatBytes,
  formatMs,
  initialRequests,
  newApiRequest,
  newRowId,
  noAuth,
  respond,
} from "./apiFixture";
import type { Request } from "./browserFixture";
import { TextBox, TextLine } from "./TextBox";
import { initialProcesses, WebToolbar, type PanelId } from "./WebToolbar";
import "./DataSyntax.css";
import "./ApiPanel.css";

type EditorTab = "headers" | "body" | "params" | "auth";
const TAB_NAMES = { headers: "Headers", body: "Body", params: "Params", auth: "Auth" } as const;

/** "as sent" shows what each request was really answered with; the others show the open one in that state. */
const states = ["as sent", "empty", "sending", "error"] as const;
type State = (typeof states)[number];
const stateChoice: LabChoice = {
  kind: "choice",
  section: "API",
  key: "state",
  label: "State",
  options: states,
  fallback: "as sent",
};

const BODY_MODES: [BodyMode, string][] = [
  ["json", "JSON"],
  ["raw", "Raw"],
  ["form", "Form"],
  ["none", "None"],
];
const AUTH_TYPES: [ApiAuth["type"], string][] = [
  ["none", "No auth"],
  ["bearer", "Bearer token"],
  ["basic", "Basic auth"],
  ["apikey", "API key"],
];

/* ─── Query rows ───────────────────────────────────────────────────────── */

/** An address before its query, the query, and what follows from its "#" on. It may still be half typed. */
function parts(url: string) {
  const hash = url.includes("#") ? url.indexOf("#") : url.length;
  const start = url.slice(0, hash).includes("?") ? url.indexOf("?") : hash;
  return { base: url.slice(0, start), query: url.slice(start + 1, hash), hash: url.slice(hash) };
}
const pairs = (query: string): ApiHeaderRow[] =>
  [...new URLSearchParams(query)].map(([name, value], index) => ({ id: `url-${index}`, name, value, enabled: true }));
/** The query that the rows that are on make; one without a name waits for it. */
const joined = (rows: readonly ApiHeaderRow[]) =>
  new URLSearchParams(rows.filter((row) => row.enabled && row.name.trim()).map((row) => [row.name.trim(), row.value])).toString();
const withQuery = (url: string, rows: readonly ApiHeaderRow[]) => {
  const { base, hash } = parts(url);
  const query = joined(rows);
  return base + (query ? "?" + query : "") + hash;
};
/** The parameters as they were edited, with those that are off or still empty. After the address itself was
 *  edited it decides, and only those that are off are kept. */
function paramRows({ url, params = [] }: ApiRequestDraft): readonly ApiHeaderRow[] {
  const query = pairs(parts(url).query);
  if (params.length && joined(params) === joined(query)) return params;
  return [...query, ...params.filter((row) => !row.enabled).map((row, index) => ({ ...row, id: `off-${index}` }))];
}

const sendsNoBody = (method: string) => method === "GET" || method === "HEAD";
const contentType = (headers: readonly { name: string; value: string }[]) =>
  headers.find((header) => header.name.toLowerCase() === "content-type")?.value ?? "";
/** What the shared highlighter colours a body as. Other types stay plain, and so does a body that would take it
 *  long: a quarter of a megabyte is about 12,000 lines. */
function textLanguage(type: string, text: string): string {
  if (text.length > 250_000) return "";
  if (/html|xml/.test(type)) return "xml";
  return type.includes("json") ? "json" : "";
}
/** The body as it goes out, as Conn decides it (`bridge.ts`); a form's fields are encoded. */
function sentBody({ method, bodyMode = "json", body, form = [] }: ApiRequestDraft): string {
  if (sendsNoBody(method) || bodyMode === "none") return "";
  if (bodyMode !== "form") return body;
  const fields = form.filter((row) => row.enabled && (row.name || row.value));
  return new URLSearchParams(fields.map((row) => [row.name, row.value])).toString();
}

/* ─── The request editor ───────────────────────────────────────────────── */

function AuthEditor({ auth, onChange }: { auth: ApiAuth; onChange: (auth: ApiAuth) => void }) {
  const field = (key: "token" | "username" | "password" | "apiKeyName" | "apiKeyValue", label: string, placeholder = "") => (
    <label className="la-auth-field">
      <span>{label}</span>
      <TextLine
        type={key === "password" ? "password" : "text"}
        value={auth[key]}
        placeholder={placeholder}
        onChange={(event) => onChange({ ...auth, [key]: event.target.value })}
      />
    </label>
  );
  if (auth.type === "none") return <p className="name-value-empty">The request sends no Authorization header of its own.</p>;
  return (
    <div className="la-auth">
      {auth.type === "bearer" && field("token", "Token", "Bearer token")}
      {auth.type === "basic" && (
        <>
          {field("username", "Username")}
          {field("password", "Password")}
        </>
      )}
      {auth.type === "apikey" && (
        <>
          {field("apiKeyName", "Key", "X-API-Key")}
          {field("apiKeyValue", "Value")}
        </>
      )}
    </div>
  );
}

function RequestEditor({
  request,
  tab,
  onTab,
  onChange,
}: {
  request: ApiRequestDraft;
  tab: EditorTab;
  onTab: (tab: EditorTab) => void;
  onChange: (patch: Partial<ApiRequestDraft>) => void;
}) {
  const auth = request.auth ?? noAuth();
  const mode = request.bodyMode ?? "json";
  const bodyless = sendsNoBody(request.method);
  const bytes = new TextEncoder().encode(sentBody(request)).length;
  const params = paramRows(request);
  const list = useRef<NameValueRowsHandle>(null);
  /** What the open tab lists, if it is a list. */
  const noun =
    tab === "headers" ? "header" : tab === "params" ? "parameter" : tab === "body" && !bodyless && mode === "form" ? "field" : null;
  const active = (rows: readonly ApiHeaderRow[]) => rows.filter((r) => r.enabled && r.name.trim()).length;
  // Params and Auth are opened from the requests menu and show as tabs only while open.
  const tabs: { id: (typeof TAB_NAMES)[EditorTab]; count?: number | undefined }[] = [
    { id: "Headers", count: active(request.headers) || undefined },
    { id: "Body" },
    ...(tab === "params" ? [{ id: "Params" as const, count: active(params) || undefined }] : []),
    ...(tab === "auth" ? [{ id: "Auth" as const }] : []),
  ];
  const formatJson = () => {
    try {
      onChange({ body: JSON.stringify(JSON.parse(request.body), null, 2) });
    } catch {
      // A body that is not JSON stays as typed.
    }
  };
  const choice = (label: string, value: string, entries: MenuEntry[]) => (
    <PanelBarGroup>
      <Menu label={label} entries={entries}>
        {(opener) => (
          <PanelBarButton label={label} caret {...opener}>
            {value}
          </PanelBarButton>
        )}
      </Menu>
    </PanelBarGroup>
  );
  return (
    <div className="la-editor">
      <PanelBar line label="Request sections">
        <PanelBarTabs
          underline
          label="Request sections"
          tabs={tabs}
          active={TAB_NAMES[tab]}
          onPick={(name) => onTab(name.toLowerCase() as EditorTab)}
        />
        {tab === "body" && bytes > 0 ? <PanelBarFigures>{[formatBytes(bytes)]}</PanelBarFigures> : <PanelBarSpacer />}
        {noun && (
          <PanelBarGroup>
            <PanelBarButton icon="add" label={`Add ${noun}`} onClick={() => list.current?.add()} />
          </PanelBarGroup>
        )}
        {tab === "body" &&
          !bodyless &&
          choice("Body format", BODY_MODES.find(([id]) => id === mode)![1], [
            ...BODY_MODES.map(([id, label]) => ({ label, checked: id === mode, run: () => onChange({ bodyMode: id }) })),
            ...(mode === "json"
              ? (["separator", { label: "Format JSON", disabled: !request.body.trim(), run: formatJson }] as MenuEntry[])
              : []),
          ])}
        {tab === "auth" &&
          choice("Auth type", AUTH_TYPES.find(([id]) => id === auth.type)![1], [
            ...AUTH_TYPES.map(([type, label]) => ({
              label,
              checked: type === auth.type,
              run: () => onChange({ auth: { ...auth, type } }),
            })),
            ...(auth.type === "apikey"
              ? ([
                  "separator",
                  { label: "Send as header", checked: auth.apiKeyIn === "header", run: () => onChange({ auth: { ...auth, apiKeyIn: "header" } }) },
                  { label: "Send as query param", checked: auth.apiKeyIn === "query", run: () => onChange({ auth: { ...auth, apiKeyIn: "query" } }) },
                ] as MenuEntry[])
              : []),
          ])}
      </PanelBar>
      <div className="la-editor-body data-syntax panel-bar-scroller">
        {tab === "headers" ? (
          <NameValueRows
            key="headers"
            ref={list}
            rows={request.headers}
            noun="header"
            empty="The request sends no headers of its own."
            onChange={(headers) => onChange({ headers })}
          />
        ) : tab === "params" ? (
          <NameValueRows
            key="params"
            ref={list}
            rows={params}
            noun="parameter"
            empty="The address has no parameters."
            onChange={(rows) => onChange({ url: withQuery(request.url, rows), params: rows })}
          />
        ) : tab === "auth" ? (
          <AuthEditor auth={auth} onChange={(next) => onChange({ auth: next })} />
        ) : bodyless ? (
          <p className="name-value-empty">{request.method} requests send no body.</p>
        ) : mode === "none" ? (
          <p className="name-value-empty">The request sends no body.</p>
        ) : mode === "form" ? (
          <NameValueRows
            key="form"
            ref={list}
            rows={request.form ?? []}
            noun="field"
            empty="The form has no fields."
            onChange={(form) => onChange({ form })}
          />
        ) : (
          <TextBox
            language={textLanguage(mode === "json" ? "json" : contentType(request.headers.filter((row) => row.enabled)), request.body)}
            value={request.body}
            placeholder={'{\n  "name": "value"\n}'}
            aria-label="Request body"
            onChange={(event) => onChange({ body: event.target.value })}
          />
        )}
      </div>
    </div>
  );
}

/* ─── The response ─────────────────────────────────────────────────────── */

function formatResponseBody(response: ApiResponse): string {
  if (response.bodyEncoding === "base64")
    return `Binary response (${formatBytes(response.size)}). The panel shows text bodies only.`;
  if (!contentType(response.headers).includes("json") && !/^\s*[[{]/.test(response.body)) return response.body;
  try {
    return JSON.stringify(JSON.parse(response.body), null, 2);
  } catch {
    return response.body;
  }
}

/** A response can be JSON without saying so. */
function bodyLanguage({ headers, body, bodyEncoding }: ApiResponse): string {
  if (bodyEncoding === "base64") return "";
  const type = contentType(headers);
  return textLanguage(!/html|xml/.test(type) && /^\s*[[{]/.test(body) ? "json" : type, body);
}

const statusTone = (status: number) =>
  status >= 500 ? "error" : status >= 400 ? "warning" : status >= 300 ? "info" : "success";

function ResponseView({ response, sending }: { response: ApiResponse | null; sending: boolean }) {
  const [tab, setTab] = useState<"body" | "headers">("body");
  const [raw, setRaw] = useState(false);
  const [copied, setCopied] = useState(false);
  const formatted = useMemo(() => (response ? formatResponseBody(response) : ""), [response]);
  const tabs = (
    <PanelBarTabs
      underline
      label="Response sections"
      tabs={[
        response && !response.error
          ? {
              id: "Response",
              count: response.status,
              tone: statusTone(response.status),
              label: `Response, status ${response.status}`,
            }
          : { id: "Response" },
        { id: "Headers", count: response?.headers.length || undefined },
      ]}
      active={tab === "body" ? "Response" : "Headers"}
      onPick={(name) => setTab(name === "Response" ? "body" : "headers")}
    />
  );
  if (!response)
    return (
      <div className="la-response">
        <PanelBar line label="Response sections">
          {tabs}
        </PanelBar>
        <div className="la-empty" role="status">
          {sending ? "Sending…" : "Send the request to see the response."}
        </div>
      </div>
    );
  const empty = formatted === "" && !response.error;
  const hasRaw = response.bodyEncoding === "text" && !empty && formatted !== response.body;
  const shown = raw && hasRaw ? response.body : formatted;
  const notices = [
    ...(response.error ? [response.error] : []),
    ...(response.truncated ? ["The body is larger than 20 MB; the panel shows the first 20 MB."] : []),
  ];
  return (
    <div className="la-response">
      <PanelBar line label="Response sections">
        {tabs}
        {tab === "body" && !response.error && (
          <PanelBarFigures>{[formatMs(response.durationMs), formatBytes(response.size)]}</PanelBarFigures>
        )}
        {tab === "body" && !empty && formatted && (
          <PanelBarGroup role="group" aria-label="Response body">
            {hasRaw && (
              <PanelBarButton
                icon="code"
                label={raw ? "Show formatted" : "Show raw"}
                aria-pressed={raw}
                onClick={() => setRaw(!raw)}
              />
            )}
            <PanelBarButton
              icon={copied ? "check" : "copy"}
              label={copied ? "Copied" : "Copy response"}
              onClick={() => {
                void navigator.clipboard?.writeText(shown).then(() => {
                  setCopied(true);
                  window.setTimeout(() => setCopied(false), 1400);
                });
              }}
            />
          </PanelBarGroup>
        )}
      </PanelBar>
      <div className="la-response-content">
        {notices.map((notice) => (
          <div className="la-notice" role="alert" key={notice}>
            <Icon name="error-circle" />
            <span>{notice}</span>
          </div>
        ))}
        <div className="la-response-body panel-bar-scroller">
          {tab === "headers" ? (
            response.headers.map((header, index) => (
              <div key={`${header.name}-${index}`} className="la-header-row">
                <span>{header.name}</span>
                <span>{header.value}</span>
              </div>
            ))
          ) : empty ? (
            <p className="la-note">
              {response.status} {response.statusText}: the response has no body.
            </p>
          ) : (
            <pre className="data-syntax">
              <HighlightedCode code={shown} language={bodyLanguage(response)} />
            </pre>
          )}
        </div>
      </div>
    </div>
  );
}

/* ─── The panel ────────────────────────────────────────────────────────── */

const STAGE_COLORS = ["#FC3D46", "#64BAFF", "#FF9C4D", "#8D76FF"];

/** What the docked toolbar lists for an answered request that carried toolbar data. */
function capture(request: ApiRequestDraft, response: ApiResponse): Request | null {
  const data = response.toolbar;
  if (!data) return null;
  const url = new URL(response.url);
  const memory = data.memoryMb * 1024 * 1024;
  const times = (sql: string) => data.queries.filter((q) => q.sql === sql).length;
  return {
    id: data.requestId,
    status: response.status,
    method: request.method,
    uri: url.pathname + url.search,
    route: data.route,
    routeUri: url.pathname,
    action: data.action,
    middleware: data.middleware,
    kind: "xhr",
    duration: response.durationMs,
    memory: `${data.memoryMb.toFixed(2)} MB`,
    memoryBytes: memory,
    real: `${data.peakMb.toFixed(2)} MB`,
    size: formatBytes(response.size),
    contentType: "JSON",
    time: new Date().toLocaleTimeString("en-GB"),
    stages: data.stages.map((stage, i) => ({
      ...stage,
      color: STAGE_COLORS[i % STAGE_COLORS.length]!,
      bytes: Math.round(memory * ([0.4, 0.35, 0.15, 0.1][i] ?? 0)),
    })),
    queries: data.queries.map((q) => ({
      sql: q.sql,
      duration: q.ms,
      duplicate: times(q.sql) > 1,
      file: "app/Http/Controllers/ThreadController.php",
      line: 31,
    })),
    models: data.models.map((m) => ({ model: m.name, retrieved: m.count })),
    props: [],
  };
}

interface Drafts {
  requests: ApiRequestDraft[];
  selectedId: string;
}

function loadDrafts(storage: DraftStorage, storageKey: string): Drafts {
  try {
    const saved = JSON.parse(storage.getItem(storageKey) ?? "null") as Drafts | null;
    if (saved?.requests?.length && saved.requests.every((r) => r && typeof r.url === "string" && Array.isArray(r.headers)))
      return saved;
  } catch {
    // Storage may be blocked or hold an invalid draft.
  }
  const requests = initialRequests();
  return { requests, selectedId: requests[0]!.id };
}

export function ApiPanel() {
  const project = useContext(LabProjectContext);
  const storageKey = `conn-gpui-lab:api-drafts:v2:${project}`;
  return <ProjectApiPanel key={storageKey} storageKey={storageKey} />;
}

function ProjectApiPanel({ storageKey }: { storageKey: string }) {
  const storage = useContext(DraftStorageContext);
  const [drafts, setDrafts] = useState(() => loadDrafts(storage, storageKey));
  const { requests, selectedId } = drafts;
  const selected = requests.find((r) => r.id === selectedId) ?? requests[0]!;
  const state = useLabChoice(stateChoice.section, stateChoice.key, stateChoice.label, states, stateChoice.fallback) as State;
  /** What is done with a request shows what comes of it. */
  const asSent = () => writeChoice(stateChoice, "as sent");
  const [tab, setTab] = useState<EditorTab>("headers");

  // What each request was last answered with, or null before it is sent. One of which nothing is known here shows
  // its saved answer.
  const [answers, setAnswers] = useState<Record<string, ApiResponse | "sending" | null>>({});
  const settle = (id: string, answer: ApiResponse | "sending" | null) => setAnswers((all) => ({ ...all, [id]: answer }));
  // oxlint-disable-next-line react-hooks/exhaustive-deps -- typing in a request does not answer it
  const unsent = useMemo(() => respond(selected), [selected.id]);
  const known = answers[selected.id];
  const own = known === undefined ? unsent : known;
  const answer = own && own !== "sending" ? own : unsent;
  let domain = "app.example.com";
  try {
    domain = new URL(selected.url).host;
  } catch {
    // Still being typed.
  }
  const refused: ApiResponse = {
    ...answer,
    error: `connect ECONNREFUSED: ${domain}`,
    status: 0,
    statusText: "",
    headers: [],
    body: "",
    size: 0,
    truncated: false,
    toolbar: null,
  };
  const response =
    state === "error" ? (answer.error ? answer : refused) : state === "as sent" && own !== "sending" ? own : null;

  const [history, setHistory] = useState<Request[]>(() => {
    const first = capture(selected, unsent);
    return first ? [first] : [];
  });
  const [pinned, setPinned] = useState<PanelId | null>(null);
  const [orbitReady, setOrbitReady] = useState(false);
  const [processes, setProcesses] = useState(initialProcesses);
  const page = useRef<HTMLDivElement>(null);
  // Several requests can be under way
  const timers = useRef<number[]>([]);
  useEffect(() => () => timers.current.forEach(window.clearTimeout), []);

  useEffect(() => {
    try {
      storage.setItem(storageKey, JSON.stringify(drafts));
    } catch {
      // The project's drafts can still be edited and sent from memory.
    }
  }, [drafts, storage, storageKey]);

  const sending = state === "sending" || (state === "as sent" && own === "sending");
  const canSend = !sending && selected.url.trim() !== "";
  const change = (patch: Partial<ApiRequestDraft>) =>
    setDrafts((current) => ({
      ...current,
      requests: current.requests.map((r) => (r.id === selected.id ? { ...r, ...patch } : r)),
    }));
  const add = (request: ApiRequestDraft) => {
    setDrafts((current) => ({ requests: [...current.requests, request], selectedId: request.id }));
    settle(request.id, null);
    asSent();
  };
  const remove = () => {
    const index = requests.findIndex((r) => r.id === selected.id);
    const rest = requests.filter((r) => r.id !== selected.id);
    if (!rest.length) {
      rest.push(newApiRequest());
      settle(rest[0]!.id, null);
    }
    asSent();
    setDrafts({ requests: rest, selectedId: rest[Math.min(index, rest.length - 1)]!.id });
  };
  const send = () => {
    if (!canSend) return;
    settle(selected.id, "sending");
    asSent();
    const reply = respond({ ...selected, body: sentBody(selected) });
    const timer = window.setTimeout(() => {
      settle(selected.id, reply);
      const next = capture(selected, reply);
      if (next) setHistory((all) => [...all, next]);
    }, 600);
    timers.current.push(timer);
  };

  const saved: MenuEntry[] = [
    ...requests.map((r) => ({
      label: apiRequestLabel(r),
      checked: r.id === selected.id,
      run: () => {
        setDrafts((current) => ({ ...current, selectedId: r.id }));
        asSent();
      },
    })),
    "separator",
    { label: "New request", run: () => add(newApiRequest()) },
    {
      label: "Duplicate",
      run: () => add({ ...selected, id: newRowId(), headers: selected.headers.map((h) => ({ ...h, id: newRowId() })) }),
    },
    { label: "Delete", run: remove },
    "separator",
    { label: "Query parameters", run: () => setTab("params") },
    { label: "Authentication", run: () => setTab("auth") },
  ];

  return (
    <section
      className="lab-api"
      aria-label="API"
      onKeyDown={(event) => {
        if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
          event.preventDefault();
          send();
        }
      }}
    >
      <PanelBar label="Request toolbar">
        <PanelBarGroup>
          <Menu label="Saved requests" align="start" entries={saved}>
            {(opener) => <PanelBarButton icon="list" label="Saved requests" {...opener} />}
          </Menu>
        </PanelBarGroup>
        <PanelBarGroup wide>
          <Menu
            label="HTTP method"
            align="start"
            entries={API_METHODS.map((method) => ({
              label: method,
              checked: method === selected.method,
              run: () => change({ method }),
            }))}
          >
            {(opener) => (
              <PanelBarButton className="la-selector" label="HTTP method" caret {...opener}>
                {selected.method}
              </PanelBarButton>
            )}
          </Menu>
          <PanelBarDivider />
          <PanelBarField
            aria-label="Request URL"
            placeholder="https://app.test/api/users"
            autoComplete="off"
            value={selected.url}
            onChange={(event) => change({ url: event.target.value })}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !event.metaKey && !event.ctrlKey && !event.nativeEvent.isComposing) {
                event.preventDefault();
                send();
              }
            }}
          />
        </PanelBarGroup>
        <PanelBarPlay
          label="Send request"
          tip="Send (⌘↵) via Conn"
          running={sending && "Sending…"}
          disabled={!canSend}
          onClick={send}
        />
      </PanelBar>
      <div className="la-page" ref={page}>
        <RequestEditor key={selected.id} request={selected} tab={tab} onTab={setTab} onChange={change} />
        <ResponseView key={`response:${selected.id}`} response={response} sending={sending} />
      </div>
      {/* The toolbar appears once a response brought toolbar data. */}
      {state !== "empty" && history.length > 0 && (
        <WebToolbar
          line
          pageRef={page}
          pinned={pinned}
          onPin={setPinned}
          requests={history}
          domain={domain}
          orbit={{
            ready: orbitReady,
            onLoad: () => setOrbitReady(true),
            processes,
            onProcess: (ids, status) =>
              setProcesses((all) => all.map((p) => (ids.includes(p.id) ? { ...p, status } : p))),
          }}
        />
      )}
    </section>
  );
}
