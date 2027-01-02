import { useMemo, useState } from "react";

import { BarButton, BarFigures, BarGroup, SectionTabs, WarningNotice } from "@/components/chrome";
import { CodeText } from "@/components/CodeText";
import { Tooltip } from "@/components/ui/tooltip";
import {
  IDLE_TEXT,
  SENDING_TEXT,
  responseBodyContent,
  responseLanguage,
  responseNotices,
  responseSummary,
} from "@/lib/responseView";
import type { ApiResponsePayload } from "@/types";

type ResponseTab = "body" | "headers";

function CopyBodyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  const label = copied ? "Copied" : "Copy response";
  return (
    <Tooltip
      label={label}
      render={
        <BarButton
          icon={copied ? "check" : "copy"}
          aria-label={label}
          onClick={() => {
            void navigator.clipboard.writeText(text).then(
              () => {
                setCopied(true);
                window.setTimeout(() => setCopied(false), 1400);
              },
              () => {},
            );
          }}
        />
      }
    />
  );
}

export function ApiResponseView({
  response: received,
  sending,
}: {
  response: ApiResponsePayload | null;
  sending: boolean;
}) {
  const [tab, setTab] = useState<ResponseTab>("body");
  const [raw, setRaw] = useState(false);
  // While the request is under way its last answer makes room for the next.
  const response = sending ? null : received;
  const body = useMemo(() => (response ? responseBodyContent(response) : null), [response]);
  const summary = response ? responseSummary(response) : null;

  const hasRawView =
    response?.bodyEncoding === "text" && !body?.empty && body?.text !== response.body;
  const displayedBody = (raw && hasRawView ? response?.body : body?.text) ?? "";
  const rawLabel = raw ? "Show formatted" : "Show raw";

  return (
    <div className="flex min-h-0 w-full flex-1 flex-col">
      <SectionTabs
        label="Response"
        value={tab}
        onChange={setTab}
        tabs={[
          {
            id: "body",
            label: "Response",
            status: summary ? { text: `${summary.status}`, variant: summary.variant } : undefined,
          },
          { id: "headers", label: "Headers", count: response?.headers.length },
        ]}
      >
        {tab === "body" ? (
          <>
            <BarFigures>{summary ? [summary.duration, summary.size] : []}</BarFigures>
            {displayedBody !== "" && !body?.empty ? (
              <BarGroup role="group" aria-label="Response body">
                {hasRawView ? (
                  <Tooltip
                    label={rawLabel}
                    render={
                      <BarButton
                        icon="code"
                        aria-label={rawLabel}
                        data-on={raw || undefined}
                        onClick={() => setRaw(!raw)}
                      />
                    }
                  />
                ) : null}
                <CopyBodyButton text={displayedBody} />
              </BarGroup>
            ) : null}
          </>
        ) : null}
      </SectionTabs>

      {!response || !body ? (
        <div
          role="status"
          className="flex min-h-0 flex-1 items-center justify-center px-4 text-center text-muted-foreground"
        >
          {sending ? SENDING_TEXT : IDLE_TEXT}
        </div>
      ) : (
        <>
          {responseNotices(response).map((notice) => (
            <WarningNotice key={notice}>{notice}</WarningNotice>
          ))}
          <div className="min-h-0 flex-1 overflow-auto">
            {tab === "headers" ? (
              response.headers.map((header, index) => (
                <div
                  // oxlint-disable-next-line react/no-array-index-key -- repeated header names such as Set-Cookie need the index
                  key={`${header.name}-${index}`}
                  className="flex gap-3 border-b border-list-line px-3 py-2 font-mono text-xs leading-[18px] break-all"
                >
                  <span className="w-2/5 shrink-0 text-muted-foreground">{header.name}</span>
                  <span className="min-w-0 text-foreground">{header.value}</span>
                </div>
              ))
            ) : body.empty ? (
              <p className="m-0 p-3 text-muted-foreground">{body.text}</p>
            ) : (
              <pre className="m-0 p-3 font-mono text-xs leading-[18px] break-all whitespace-pre-wrap text-foreground">
                <CodeText
                  language={responseLanguage(response, displayedBody)}
                  text={displayedBody}
                />
              </pre>
            )}
          </div>
        </>
      )}
    </div>
  );
}
