import { lazy, memo, Suspense, useMemo, useState, type ReactNode } from "react";

import { record } from "@/catalog";
import { prettyJson } from "@/schema";
import {
  formatMs,
  readCallResult,
  imageDataUrl,
  prettyJsonText,
  type ResultBlock,
} from "@/results";
import { Bar, BarButton, BarGroup, Tabs } from "./Chrome";
import { JsonCode } from "./JsonCode";

const ResultMarkdown = lazy(() => import("./ResultMarkdown"));

/**
 * Up to this many characters a response has colours, and is Markdown: more would freeze the panel. Markdown
 * costs more, as log lines with their [brackets] take Chromium's engine far longer than their length says.
 */
const COLOURS_UP_TO = 250_000;
const MARKDOWN_UP_TO = 100_000;

const Json = ({ code, plain }: { code: string; plain: boolean }) => (
  <pre>{plain ? code : <JsonCode code={code} />}</pre>
);

/** How a result is read: its blocks, with each message's role for a prompt's, and all of it as JSON. */
function readAnswer(value: unknown, rawReply?: string | null) {
  const obj = record(value) ? value : {};
  const messages = Array.isArray(obj.messages) ? obj.messages.filter(record) : [];
  const content = Array.isArray(obj.content)
    ? obj.content
    : Array.isArray(obj.contents)
      ? obj.contents
      : messages.map((m) => m.content);
  const result = readCallResult({ ...obj, content });
  const blocks = result.blocks.map((block, i) => {
    const image = imageDataUrl(block);
    const role = messages[i]?.role;
    return {
      block,
      role: messages[i] && (typeof role === "string" ? role : "message"),
      image,
      /** Its text when that is JSON, or all of it when it has none. */
      json: block.text === undefined ? prettyJson(block.raw) : prettyJsonText(block.text),
    };
  });
  const structured = result.hasStructuredContent ? prettyJson(result.structuredContent) : null;
  const text = result.blocks.map((block) => block.text ?? prettyJson(block.raw));
  if (structured !== null) text.push(structured);
  const json = rawReply ?? prettyJson(value);
  let size = (rawReply?.length ?? 0) + (structured?.length ?? 0);
  for (const { block, image, json } of blocks) if (!image) size += (json ?? block.text)!.length;
  return { isError: result.isError, blocks, structured, text, json, size };
}

const Block = memo(function Block({
  block,
  image,
  json,
  raw,
  plain,
}: {
  block: ResultBlock;
  image: string | null;
  json: string | null;
  raw: boolean;
  plain: boolean;
}) {
  if (image) return <img src={image} alt={block.mimeType + " result"} />;
  if (json !== null) return <Json code={json} plain={plain} />;
  if (raw) return <pre>{block.text}</pre>;
  return (
    <Suspense fallback={<p>{block.text}</p>}>
      <ResultMarkdown text={block.text!} />
    </Suspense>
  );
});

/**
 * What came back, under its own row of tabs, which is there before too: `children` stand in for a
 * result that is not there, `failed` when an error took its place. It is read again only when another
 * one comes, not with every key in an argument.
 */
export const ResponseView = memo(function ResponseView({
  value,
  rawReply,
  durationMs,
  failed,
  children,
}: {
  value?: unknown;
  rawReply?: string | null;
  durationMs?: number;
  failed?: boolean;
  children?: ReactNode;
}) {
  const [tab, setTab] = useState<"Result" | "JSON">("Result");
  const [raw, setRaw] = useState(false),
    [copyStatus, setCopyStatus] = useState("");
  const { isError, blocks, structured, text, json, size } = useMemo(
    () => readAnswer(value, rawReply),
    [value, rawReply],
  );
  const copyText = tab === "JSON" || rawReply || !text.length ? json : text.join("\n\n");
  const plain = size > COLOURS_UP_TO;
  const markdown = size <= MARKDOWN_UP_TO;
  const canFormat = markdown && blocks.some(({ block, json }) => block.text && json === null);
  const copied = copyStatus === "Copied";
  const answered = durationMs !== undefined;
  return (
    <>
      <Bar line label="Response toolbar">
        <Tabs
          label="Response"
          active={tab}
          onSelect={(next) => {
            setTab(next);
            setCopyStatus("");
          }}
          items={[
            { id: "Result", error: failed || isError ? "Error" : undefined },
            { id: "JSON" },
          ]}
        />
        {answered && (
          <>
            <span className="panel-bar-text panel-bar-figures">
              <span>{formatMs(durationMs)}</span>
            </span>
            <BarGroup role="group" aria-label="Response content">
              {tab === "Result" && canFormat && (
                <BarButton
                  label={raw ? "Show formatted" : "Show raw Markdown"}
                  icon={raw ? "list" : "file-code"}
                  aria-pressed={raw}
                  onClick={() => setRaw(!raw)}
                />
              )}
              <BarButton
                icon={copied ? "check" : "copy"}
                label={copyStatus || (tab === "JSON" ? "Copy JSON" : "Copy raw text")}
                onClick={() => {
                  void (navigator.clipboard?.writeText(copyText) ?? Promise.reject()).then(
                    () => setCopyStatus("Copied"),
                    () => setCopyStatus("Clipboard unavailable"),
                  );
                }}
              />
            </BarGroup>
            <span className="mcp-sr-only" role="status">
              {copyStatus}
            </span>
          </>
        )}
      </Bar>
      {!answered ? (
        children
      ) : (
        <div className="mcp-output panel-bar-scroller">
          {isError && (
            <span role="alert" className="mcp-sr-only">
              The call returned an error.
            </span>
          )}
          {tab === "JSON" ? (
            <Json code={json} plain={json.length > COLOURS_UP_TO} />
          ) : (
            <>
              {rawReply && (
                <div role="alert">
                  <p>
                    The reply contains numbers this page cannot represent exactly. Exact host reply
                  </p>
                  <Json code={rawReply} plain={plain} />
                </div>
              )}
              {blocks.map(({ block, role, image, json }) => (
                <div key={block.id} className="mcp-block">
                  {role && <span className="mcp-message-role">{role}</span>}
                  {block.uri && (
                    <p>
                      {block.uri}
                      {block.mimeType && " · " + block.mimeType}
                    </p>
                  )}
                  <Block block={block} image={image} json={json} raw={raw || !markdown} plain={plain} />
                </div>
              ))}
              {structured !== null && (
                <div className="mcp-block">
                  <p>Structured content</p>
                  <Json code={structured} plain={plain} />
                </div>
              )}
              {!text.length && <p>The server returned no content.</p>}
            </>
          )}
        </div>
      )}
    </>
  );
});
