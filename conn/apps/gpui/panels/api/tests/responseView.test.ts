import { describe, expect, test } from "bun:test";

import {
  responseBodyContent,
  responseLanguage,
  responseNotices,
  responseSummary,
  statusVariant,
  TRUNCATED_NOTICE,
} from "../src/lib/responseView";
import { COLOUR_LIMIT } from "../src/lib/syntax";
import { apiRequestLabel, formatBytes, formatMs } from "../src/lib/utils";
import type { ApiResponsePayload } from "../src/types";

// Rows mirror the native cases in crates/conn-api-client (format.rs, store.rs, response_view.rs).
describe("native response pane port", () => {
  test("formats durations and sizes as conn-api-client does", () => {
    expect([4.271, 42.5, 245.4, 999.6, 30_240, 125_000].map(formatMs)).toEqual([
      "4.27 ms",
      "42.5 ms",
      "245 ms",
      "1.00 s",
      "30.2 s",
      "2 min 5 s",
    ]);
    expect([512, 10_209, 1_572_864].map(formatBytes)).toEqual(["512 B", "9.97 KB", "1.50 MB"]);
  });

  test("labels requests by method and path", () => {
    expect(apiRequestLabel({ method: "GET", url: "https://app.test/api/users?page=2" })).toBe(
      "GET /api/users?page=2",
    );
    expect(apiRequestLabel({ method: "POST", url: "" })).toBe("POST New request");
    expect(apiRequestLabel({ method: "GET", url: "app.te" })).toBe("GET app.te");
  });

  test("summarizes, colors and describes empty and failed responses", () => {
    const base: ApiResponsePayload = {
      error: null,
      status: 204,
      statusText: "No Content",
      url: "https://app.test/",
      headers: [],
      body: "",
      bodyEncoding: "text",
      size: 0,
      truncated: false,
      durationMs: 3,
    };
    expect([200, 302, 404, 500].map(statusVariant)).toEqual([
      "success",
      "info",
      "warning",
      "error",
    ]);
    expect(responseBodyContent(base)).toEqual({
      text: "204 No Content: the response has no body.",
      empty: true,
    });
    expect(responseSummary({ ...base, error: "Failed to fetch", status: 0 })).toBeNull();
    expect(responseBodyContent({ ...base, body: '{"a":1}' }).text).toBe('{\n  "a": 1\n}');
  });

  const received = (over: Partial<ApiResponsePayload>): ApiResponsePayload => ({
    error: null,
    status: 200,
    statusText: "OK",
    url: "https://app.test/",
    headers: [{ name: "Content-Type", value: "application/json" }],
    body: "",
    bodyEncoding: "text",
    size: over.body?.length ?? 0,
    truncated: false,
    durationMs: 3,
    ...over,
  });

  test("binary and failed responses say so in plain words", () => {
    const binary = received({ body: "e30=", bodyEncoding: "base64", size: 48_213 });
    const { text, empty } = responseBodyContent(binary);
    expect(text).toBe("Binary response (47.08 KB). The panel shows text bodies only.");
    expect(empty).toBe(false);
    expect(responseLanguage(binary, text)).toBeNull();

    const failed = received({ error: "connection refused", status: 0, headers: [] });
    expect(responseNotices(failed)).toEqual(["connection refused"]);
    expect(responseBodyContent(failed)).toEqual({ text: "", empty: false });
    expect(responseNotices(received({ truncated: true }))).toEqual([TRUNCATED_NOTICE]);
  });

  test("a very large body is shown whole, without colours", () => {
    const rows = Array.from({ length: 20_000 }, (_, id) => ({ id, name: `user-${id}` }));
    const large = received({ body: JSON.stringify(rows) });
    const { text } = responseBodyContent(large);
    expect(text).toBe(JSON.stringify(rows, null, 2));
    expect(responseLanguage(large, text)).toBeNull();
    // Indented it is past the limit, as received it is not.
    const spread = received({ body: `[${"1,".repeat(60_000)}1]` });
    expect(spread.body.length).toBeLessThan(COLOUR_LIMIT);
    expect(responseLanguage(spread, spread.body)).toBe("json");
    expect(responseLanguage(spread, responseBodyContent(spread).text)).toBeNull();
  });

  test("large numbers, repeated keys and their order are shown as received", () => {
    const body = '{"z":12345678901234567890,"a":1.0,"z":2e400,"1":0}';
    expect(responseBodyContent(received({ body })).text.replace(/\s/g, "")).toBe(body);
  });

  test("the colours follow the content type, and JSON that does not say so", () => {
    const language = (type: string, body: string) =>
      responseLanguage(received({ headers: [{ name: "content-type", value: type }], body }), body);
    expect(language("application/json; charset=utf-8", "{}")).toBe("json");
    expect(language("text/plain", '\n{"a":1}')).toBe("json");
    expect(language("text/html", "[<b>x</b>]")).toBe("xml");
    expect(language("text/csv", "id,name")).toBeNull();
  });
});
