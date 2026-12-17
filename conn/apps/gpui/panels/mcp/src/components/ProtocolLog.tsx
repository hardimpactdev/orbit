import { useCallback, useEffect, useRef, useState } from "react";
import { projectKeyOf, useMcpPanelStore } from "@/store";
import type { LogEntry } from "@/types";
import { prettyJson } from "@/schema";
import { Empty } from "./Chrome";
import { Icon } from "./Icon";

export function useProtocolLog(visible: boolean) {
  const { scope, context, host, selectedServerId, servers, loadServers } = useMcpPanelStore();
  const project = projectKeyOf({ context }),
    owner = context?.ownerKey;
  const generation =
    servers.status === "ready"
      ? servers.value.find((s) => s.id === selectedServerId)?.logGeneration
      : undefined;
  const binding = JSON.stringify([scope, owner, selectedServerId, generation]);
  const [snapshot, setSnapshot] = useState<{
    binding: string;
    entries: LogEntry[];
    error?: string;
  }>();
  const sequence = useRef(0),
    clearing = useRef(false);
  const request = useCallback(
    async (clear = false) => {
      if (
        !host?.log ||
        !project ||
        !owner ||
        !selectedServerId ||
        generation === undefined ||
        clearing.current
      )
        return;
      const token = ++sequence.current;
      if (clear) clearing.current = true;
      try {
        const r = await host.log(
          clear ? "clearProtocolLog" : "protocolLog",
          project,
          owner,
          selectedServerId,
          generation,
        );
        if (sequence.current === token)
          setSnapshot({ binding, entries: r.generation === generation ? r.value : [] });
      } catch (e) {
        if (sequence.current === token)
          setSnapshot({ binding, entries: [], error: e instanceof Error ? e.message : String(e) });
      } finally {
        if (clear) clearing.current = false;
      }
    },
    [host, project, owner, selectedServerId, generation, binding],
  );

  useEffect(() => {
    // Server snapshots, calls and connection transitions can all add native protocol entries.
    const stop = useMcpPanelStore.subscribe((next, previous) => {
      if (
        next.servers !== previous.servers ||
        next.invocation !== previous.invocation ||
        next.connection !== previous.connection
      )
        void request();
    });
    // oxlint-disable-next-line react/set-state-in-effect -- the asynchronous native snapshot supplies the rows.
    void request();
    return () => {
      sequence.current++;
      stop();
    };
  }, [request]);
  useEffect(() => {
    if (!visible) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      if (document.visibilityState === "visible") await loadServers();
      if (active) timer = setTimeout(() => void refresh(), 1500);
    }
    void refresh();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [visible, loadServers]);
  return {
    entries: snapshot?.binding === binding ? snapshot.entries : [],
    error: snapshot?.binding === binding ? snapshot.error : undefined,
    clear: () => void request(true),
    binding,
  };
}
export function ProtocolLog({ entries, error }: { entries: LogEntry[]; error?: string }) {
  if (!entries.length)
    return <Empty>{error || "Messages between the panel and the server appear here."}</Empty>;
  return (
    <section className="mcp-log mcp-scroll" aria-label="Protocol log">
      {entries.map((e) => {
        const label =
          e.kind === "closed"
            ? "Connection closed"
            : e.kind === "stderr"
              ? e.text?.trimEnd()
              : e.kind === "receive" && e.method && e.rpcId !== null
                ? e.method + " result"
                : (e.method ?? "response");
        const row = (
          <>
            <Icon
              name={
                e.kind === "send"
                  ? "arrow-up"
                  : e.kind === "receive"
                    ? "chevron-down"
                    : e.kind === "stderr"
                      ? "terminal-window"
                      : "plug"
              }
            />
            <span>{label}</span>
            {e.isError && <small>error</small>}
            <code>{e.rpcId !== null && "#" + e.rpcId}</code>
            <time>{new Date(e.at).toISOString().slice(11, 23)}</time>
          </>
        );
        // Stable row ids keep each row's open state across the log's refreshes.
        return e.message ? (
          <details key={e.id}>
            <summary>{row}</summary>
            <pre>{prettyJson(e.message)}</pre>
          </details>
        ) : (
          <div key={e.id} className="mcp-log-row">
            {row}
          </div>
        );
      })}
    </section>
  );
}
