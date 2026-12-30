import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import type { CatalogPage, Item } from "@/catalog";
import { projectKeyOf, useMcpPanelStore } from "@/store";
import type { Timed } from "@/host";
import { Argument, Arguments, CallForm, FieldsList, type ArgumentField } from "./Arguments";
import { Bar, BarSpacer, Empty, Notice, Pill, Play, Rail, Tabs } from "./Chrome";
import { ResponseView } from "./ResponseView";

export type ListKind = "resources" | "prompts";
export interface Page {
  data?: CatalogPage;
  error?: string;
  loading?: boolean;
}
export function useCatalog(kind: ListKind, offered: boolean, revision: number): Page {
  const { host, context, connection, catalogGeneration } = useMcpPanelStore();
  const project = projectKeyOf({ context });
  const owner = context?.ownerKey;
  const server = connection.status === "connected" ? connection.serverId : null;
  const generation = catalogGeneration();
  const binding = JSON.stringify([
    useMcpPanelStore((s) => s.scope),
    owner,
    project,
    server,
    generation,
    kind,
    offered,
  ]);
  const [page, update] = useState<Page & { binding?: string; revision?: number }>({});

  useEffect(() => {
    let current = true;
    const setPage = (p: Page) => update({ ...p, binding, revision });
    if (!offered || !host?.catalog || !server || !project || !owner || generation === undefined)
      return;

    host
      .catalog(kind, project, owner, server, generation)
      .then((reply) => {
        if (current && (reply.generation === undefined || reply.generation === generation))
          setPage({ data: reply.value });
      })
      .catch((e) => {
        if (current)
          setPage({
            error: /unknown variant/.test(String(e.message))
              ? "This host does not expose the " + kind + " list."
              : String(e.message ?? e),
          });
      });
    return () => {
      current = false;
    };
  }, [kind, host, project, owner, server, generation, offered, revision, binding]);
  return page.binding === binding
    ? { ...page, loading: page.loading || page.revision !== revision }
    : {
        loading:
          offered &&
          !!host?.catalog &&
          !!server &&
          !!project &&
          !!owner &&
          generation !== undefined,
      };
}

interface DetailMode {
  play: boolean;
  setPlay: (value: boolean) => void;
}

export function CatalogBrowser({
  kind,
  page,
  error,
  canRead,
  play,
  setPlay,
}: DetailMode & {
  kind: ListKind;
  page: Page;
  error?: string;
  canRead: boolean;
}) {
  const items = page.data?.items ?? [];
  const [selected, select] = useState<string>();
  const item = items.find((i) => i.id === selected) ?? items[0];
  const title = kind === "resources" ? "Resources" : "Prompts";
  return (
    <div className="mcp-catalog">
      <Rail
        kind={title}
        items={items.map((i) => ({
          id: i.id,
          label: i.title || i.name,
          detail: i.uri ?? i.uriTemplate ?? i.description,
        }))}
        selected={item?.id}
        select={select}
        templates={items.find((i) => i.uriTemplate)?.id}
        error={[error, page.data?.resourcesError, page.data?.templatesError, page.error]
          .filter((v, i, a) => v && a.indexOf(v) === i)
          .join("\n")}
        loading={page.loading}
      />
      {item ? (
        <CatalogDetail
          key={item.id}
          play={play}
          setPlay={setPlay}
          kind={kind}
          item={item}
          canRead={canRead && !page.loading}
        />
      ) : (
        <Empty>
          {page.loading
            ? "Listing " + kind + "…"
            : page.error || page.data?.resourcesError || page.data?.templatesError || error
              ? "The " + kind + " list is unavailable."
              : "This server has no " + kind + "."}
        </Empty>
      )}
    </div>
  );
}
function CatalogDetail({
  kind,
  item,
  canRead,
  play,
  setPlay,
}: DetailMode & { kind: ListKind; item: Item; canRead: boolean }) {
  const [values, setValues] = useState<Record<string, string>>({});
  const [result, setResult] = useState<Timed<unknown>>();
  const [error, setError] = useState<string>();
  /** The required argument that kept it from running. */
  const [missing, setMissing] = useState<string>();
  const [busy, setBusy] = useState(false);
  const form = useId();
  const pending = useRef(false);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const fields: ArgumentField[] = (
    item.arguments ?? (item.variables ?? []).map((name) => ({ name, required: true }))
  ).map((field) => ({ ...field, fieldType: "string", required: !!field.required }));
  const valueOf = (name: string) => (Object.hasOwn(values, name) ? values[name] : "");
  const binding = useMcpPanelStore((s) =>
    JSON.stringify([
      s.scope,
      s.context?.ownerKey,
      s.context?.workspaceRoot,
      s.selectedServerId,
      s.catalogGeneration(),
    ]),
  );
  const resource = kind === "resources",
    noun = resource ? "resource" : "prompt",
    action = resource ? "Read resource" : "Get prompt",
    noArguments = "This " + noun + " takes no arguments.";
  async function run() {
    const s = useMcpPanelStore.getState(),
      gen = s.catalogGeneration(),
      project = projectKeyOf(s);
    const owner = s.context?.ownerKey;
    if (
      !owner ||
      binding !==
        JSON.stringify([s.scope, owner, s.context?.workspaceRoot, s.selectedServerId, gen])
    )
      return;
    if (
      !s.host?.read ||
      !project ||
      gen === undefined ||
      s.connection.status !== "connected" ||
      !canRead ||
      pending.current
    )
      return;
    const empty = fields.find((field) => field.required && valueOf(field.name) === "");
    setMissing(empty?.name);
    if (empty) return;
    pending.current = true;
    setBusy(true);
    setError(undefined);
    setResult(undefined);
    try {
      const r = await s.host.read(
        resource ? "readResource" : "getPrompt",
        project,
        owner,
        s.connection.serverId,
        gen,
        item.id,
        values,
      );
      if (mounted.current && (r.generation === undefined || r.generation === gen)) setResult(r);
    } catch (e) {
      if (mounted.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      pending.current = false;
      if (mounted.current) setBusy(false);
    }
  }
  let answer: ReactNode;
  if (error) answer = <Notice>{error}</Notice>;
  else if (busy) answer = <Empty>Running…</Empty>;
  else
    answer = (
      <Empty>
        {resource
          ? "Read the resource to see its contents."
          : "Get the prompt to see its messages."}
      </Empty>
    );
  return (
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
            <Play
              form={form}
              label={action}
              item={item.title || item.name}
              running={busy && action}
              disabled={!canRead}
            />
          </>
        )}
      </Bar>
      {!play ? (
        <div className="mcp-overview mcp-scroll">
          <div className="mcp-item-summary">
            <div className="mcp-item-title">
              <strong>{item.title || item.name}</strong>
              {!resource && item.title && item.title !== item.name && <code>{item.name}</code>}
              {item.mimeType && <Pill>{item.mimeType}</Pill>}
            </div>
            {item.description && <p>{item.description}</p>}
            {resource && <code>{item.uri ?? item.uriTemplate}</code>}
          </div>
          {!resource &&
            (fields.length > 0 ? (
              <FieldsList fields={fields} />
            ) : (
              <p className="mcp-part-none">{noArguments}</p>
            ))}
        </div>
      ) : (
        <>
          <CallForm id={form} wrong={missing} onRun={() => void run()}>
            {fields.length === 0 ? (
              <p className="mcp-no-arguments">{noArguments}</p>
            ) : (
              <Arguments>
                {fields.map((field) => (
                  <Argument
                    key={field.name}
                    field={field}
                    value={valueOf(field.name)}
                    error={field.name === missing ? field.name + " is required." : undefined}
                    onChange={(v) => {
                      setMissing(undefined);
                      setValues({ ...values, [field.name]: v });
                    }}
                  />
                ))}
              </Arguments>
            )}
          </CallForm>
          {result ? (
            <ResponseView
              key="answer"
              value={result.value}
              rawReply={result.rawReply}
              durationMs={result.durationMs}
            />
          ) : (
            <ResponseView key="waiting" failed={!!error}>
              {answer}
            </ResponseView>
          )}
        </>
      )}
    </section>
  );
}
