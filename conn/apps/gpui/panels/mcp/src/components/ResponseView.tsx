import { lazy, Suspense, useMemo, useState } from "react";

import { record } from "@/catalog";
import { prettyJson } from "@/schema";
import {
  formatMs,
  readCallResult,
  imageDataUrl,
  prettyJsonText,
  type ResultBlock,
} from "@/results";
import { Tabs, Tool } from "./Chrome";
import { JsonCode } from "./JsonCode";

const ResultMarkdown = lazy(() => import("./ResultMarkdown"));

function Block({ block, raw }: { block: ResultBlock; raw: boolean }) {
  const image = imageDataUrl(block);
  if (image) return <img src={image} alt={block.mimeType + " result"} />;
  if (block.text === undefined)
    return (
      <pre>
        <JsonCode code={prettyJson(block.raw)} />
      </pre>
    );
  const json = prettyJsonText(block.text);
  if (json)
    return (
      <pre>
        <JsonCode code={json} />
      </pre>
    );
  if (raw) return <pre>{block.text}</pre>;
  return (
    <Suspense fallback={<p>{block.text}</p>}>
      <ResultMarkdown text={block.text} />
    </Suspense>
  );
}

export function ResponseView({
  value,
  rawReply,
  durationMs,
}: {
  value: unknown;
  rawReply?: string | null;
  durationMs: number;
}) {
  const [tab, setTab] = useState<"Result" | "JSON">("Result");
  const [raw, setRaw] = useState(false),
    [copyStatus, setCopyStatus] = useState("");
  const { result, roles } = useMemo(() => {
    const obj = record(value) ? value : {};
    const messages = Array.isArray(obj.messages) ? obj.messages.filter(record) : [];
    const content = Array.isArray(obj.content)
      ? obj.content
      : Array.isArray(obj.contents)
        ? obj.contents
        : messages.map((m) => m.content);
    return {
      result: readCallResult({ ...obj, content }),
      roles: messages.map((m) => (typeof m.role === "string" ? m.role : "message")),
    };
  }, [value]);
  const json = rawReply ?? prettyJson(value);
  const text = result.blocks.map((b) => b.text ?? prettyJson(b.raw));
  if (result.hasStructuredContent) text.push(prettyJson(result.structuredContent));
  const copyText = tab === "JSON" || rawReply || !text.length ? json : text.join("\n\n");
  const canFormat = result.blocks.some((b) => b.text && !prettyJsonText(b.text));
  const copied = copyStatus === "Copied";
  return (
    <section className="mcp-result">
      <Tabs
        label="Response"
        active={tab}
        onSelect={(next) => {
          setTab(next);
          setCopyStatus("");
        }}
        items={[{ id: "Result" }, { id: "JSON" }]}
        trailing={
          <span className="mcp-call-status">
            {result.isError && <span role="alert">Error</span>}
            {formatMs(durationMs)}
          </span>
        }
      />
      <div className="mcp-result-body">
        <div className="mcp-result-actions mcp-tools">
          {tab === "Result" && canFormat && (
            <Tool
              label={raw ? "Show formatted" : "Show raw Markdown"}
              icon={raw ? "list" : "file-code"}
              pressed={raw}
              onClick={() => setRaw(!raw)}
            />
          )}
          <Tool
            icon={copied ? "check" : "copy"}
            label={copyStatus || (tab === "JSON" ? "Copy JSON" : "Copy raw text")}
            onClick={() => {
              void (navigator.clipboard?.writeText(copyText) ?? Promise.reject()).then(
                () => setCopyStatus("Copied"),
                () => setCopyStatus("Clipboard unavailable"),
              );
            }}
          />
          <span className="mcp-sr-only" role="status">
            {copyStatus}
          </span>
        </div>
        <div className="mcp-output">
          {tab === "JSON" ? (
            <pre>
              <JsonCode code={json} />
            </pre>
          ) : (
            <>
              {rawReply && (
                <div role="alert">
                  <p>
                    The reply contains numbers this page cannot represent exactly. Exact host reply
                  </p>
                  <pre>
                    <JsonCode code={rawReply} />
                  </pre>
                </div>
              )}
              {result.blocks.map((block, i) => (
                <div key={block.id} className="mcp-block">
                  {roles[i] && <span className="mcp-message-role">{roles[i]}</span>}
                  {block.uri && (
                    <p>
                      {block.uri}
                      {block.mimeType && " · " + block.mimeType}
                    </p>
                  )}
                  <Block block={block} raw={raw} />
                </div>
              ))}
              {result.hasStructuredContent && (
                <div className="mcp-block">
                  <p>Structured content</p>
                  <pre>
                    <JsonCode code={prettyJson(result.structuredContent)} />
                  </pre>
                </div>
              )}
              {!text.length && <p>The server returned no content.</p>}
            </>
          )}
        </div>
      </div>
    </section>
  );
}
