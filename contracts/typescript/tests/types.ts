// Type checked by `tsc --noEmit`; never run. Each `@ts-expect-error` must stay an error.
import { document } from "../gateway-bridge.export.ts";
import { call, type AnswerWith, type BridgeConfig, type Json, type PathParams } from "../src/index.ts";

type Shown = AnswerWith<"operation-show", 200>["body"];
type Refused = AnswerWith<"operation-show", 403 | 404>["body"];

// The document's own examples (the same answers as contracts/conn-session.json, which Orbit's
// `openapi_examples_are_the_shared_session_contract` keeps equal) satisfy the derived 200 type.
const examples = document.paths["/api/v1/operations/{id}"].get.responses["200"].content["application/json"].examples;
examples.conn_session_hold_succeeded.value satisfies Shown;
examples.conn_session_hold_failed.value satisfies Shown;

// The derived type keeps the document's literal and nullable fields.
declare const shown: Shown;
shown.data.status satisfies "queued" | "running" | "succeeded" | "failed" | "cancelled";
shown.data.error_code satisfies string | null;
shown.data.poll_after_seconds satisfies number | null;
// @ts-expect-error status is a closed enum
shown.data.status satisfies "done";
// @ts-expect-error error_code may be null
shown.data.error_code satisfies string;
// `input` and `result` are any JSON value (a `node.action` teardown report is an array), never `unknown`;
// a phase state is the node's label.
shown.data.result satisfies Json;
shown.data.input satisfies Json;
[{ name: "drain", seconds: 0.5 }] satisfies Shown["data"]["result"];
"paused" satisfies NonNullable<Shown["data"]["progress"]>[number]["state"];
// @ts-expect-error a result is JSON, not undefined
undefined satisfies Shown["data"]["result"];
// @ts-expect-error a phase state is a string
7 satisfies NonNullable<Shown["data"]["progress"]>[number]["state"];

({ error: { code: "not_found", message: "Operation not found" } }) satisfies Refused;
// @ts-expect-error an error answer needs its message
({ error: { code: "not_found" } }) satisfies Refused;

({ id: "x" }) satisfies PathParams<"operation-show">;
// @ts-expect-error the path parameter is required
({}) satisfies PathParams<"operation-show">;

declare const bridge: BridgeConfig;
async function calls() {
  const answer = await call(bridge, "operation-show", { id: "00000000-0000-4000-8000-000000000001" });
  if (answer.status === 200) answer.body.data.kind satisfies string;
  else answer.body.error.code satisfies string;
  // @ts-expect-error 202 is not a documented answer of operation-show
  if (answer.status === 202) return;
  // @ts-expect-error the held session is denied: it carries a bearer token and stays HTTP-only
  await call(bridge, "conn-environment-session", { environment: "env-default" });
  // @ts-expect-error operations outside the export cannot be named
  await call(bridge, "conn-me", {});
  // @ts-expect-error the wake is a write: the export holds reads only
  await call(bridge, "instance-wake", { instance: "12" });
}
void calls;
