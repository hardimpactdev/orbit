// Typed calls to the Orbit Gateway through Conn's Desktop bridge (`api.send`): a
// panel posts `POST <bridge>/api/send` with its bearer, and the desktop relays the request to
// `https://gateway.orbit/api/v1/*` (stripping routing headers for `gateway.orbit`). Only
// operations in `scope.eligible` can be called; a denied or unknown operation is refused here
// before any request is made.
//
// The bridge's own envelope (`ApiRequest`/`ApiResponse` in conn/crates/conn-api-client) is not in
// the Gateway document. The two interfaces below name only the fields this module reads or sends.
import { scope } from "../gateway-bridge.export.ts";
import {
  answerSchemas,
  violation,
  type Answer,
  type DeniedOperationId,
  type EligibleOperationId,
  type PathParams,
} from "./schema.ts";

/** The bridge a Conn panel receives: its loopback URL and per-session bearer. */
export interface BridgeConfig {
  readonly url: string;
  readonly token: string;
}

/** The bridge's `/api/send` request body (Conn's `ApiRequest`). */
interface BridgeRequest {
  method: string;
  url: string;
  headers: { name: string; value: string }[];
  body: null;
  timeoutMs: number;
}

/** The fields of the bridge's `/api/send` answer this module reads (Conn's `ApiResponse`). */
interface BridgeResponse {
  error: string | null;
  status: number;
  body: string;
  bodyEncoding: "text" | "base64";
  truncated: boolean;
}

/** Why a call did not produce a documented answer. Its message never holds an answer's contents. */
export type BridgeErrorCode =
  | "operation_denied"
  | "operation_unknown"
  | "invalid_parameter"
  | "bridge_denied"
  | "bridge_failed"
  | "undocumented_status"
  | "contract_mismatch";

export class BridgeError extends Error {
  readonly code: BridgeErrorCode;
  constructor(code: BridgeErrorCode, message: string) {
    super(message);
    this.name = "BridgeError";
    this.code = code;
  }
}

export interface CallOptions {
  readonly signal?: AbortSignal;
  readonly timeoutMs?: number;
  /** Injected for tests; the global `fetch` otherwise. */
  readonly fetch?: typeof fetch;
}

/** The Gateway URL of an eligible operation with its path parameters filled in. */
export function gatewayUrl<Id extends EligibleOperationId>(id: Id, params: PathParams<Id>): string {
  const route = scope.eligible[id];
  const values = params as Record<string, unknown>;
  const path = route.path.replace(/\{([^}]+)\}/g, (_, name: string) => {
    const value = values[name];
    if (typeof value !== "string" || value.length === 0 || value.length > 256) {
      throw new BridgeError("invalid_parameter", `${id}: path parameter ${name} must be a non-empty string`);
    }
    return encodeURIComponent(value);
  });
  return `${scope.origin}${path}`;
}

function refuseOutOfScope(id: string): never {
  if (Object.hasOwn(scope.denied, id)) {
    const denied = scope.denied[id as DeniedOperationId];
    throw new BridgeError("operation_denied", `${id} is not available through the scoped bridge: ${denied.reason}`);
  }
  throw new BridgeError("operation_unknown", `${id} is not an eligible bridge operation`);
}

/**
 * Calls an eligible Gateway operation through the scoped bridge and returns its documented
 * answer, checked against the exported schema. Throws `BridgeError` otherwise.
 */
export async function call<Id extends EligibleOperationId>(
  bridge: BridgeConfig,
  id: Id,
  params: PathParams<Id>,
  options: CallOptions = {},
): Promise<Answer<Id>> {
  if (!Object.hasOwn(scope.eligible, id)) refuseOutOfScope(id);
  const route = scope.eligible[id];
  const request: BridgeRequest = {
    method: route.method,
    url: gatewayUrl(id, params),
    headers: [{ name: "Accept", value: "application/json" }],
    body: null,
    timeoutMs: options.timeoutMs ?? 15000,
  };
  const send = options.fetch ?? fetch;
  const reply = await send(new URL("/api/send", bridge.url), {
    method: "POST",
    headers: { Authorization: `Bearer ${bridge.token}`, "Content-Type": "application/json" },
    credentials: "omit",
    redirect: "error",
    cache: "no-store",
    referrerPolicy: "no-referrer",
    signal: options.signal ?? null,
    body: JSON.stringify(request),
  });
  if (reply.status === 401 || reply.status === 403) {
    throw new BridgeError("bridge_denied", `the bridge refused ${id} (HTTP ${reply.status})`);
  }
  if (!reply.ok) throw new BridgeError("bridge_failed", `the bridge answered HTTP ${reply.status}`);
  const forwarded = (await reply.json()) as BridgeResponse;
  if (forwarded.error) throw new BridgeError("bridge_failed", `${id}: no answer from the Gateway`);
  if (forwarded.truncated || forwarded.bodyEncoding !== "text") {
    throw new BridgeError("bridge_failed", `${id}: the Gateway answer was truncated or not text`);
  }
  const schemas = answerSchemas(id);
  if (!schemas.has(forwarded.status)) {
    throw new BridgeError("undocumented_status", `${id}: undocumented status ${forwarded.status}`);
  }
  const schema = schemas.get(forwarded.status) ?? null;
  let body: unknown;
  if (schema) {
    try {
      body = JSON.parse(forwarded.body);
    } catch {
      throw new BridgeError("contract_mismatch", `${id} ${forwarded.status}: the answer is not JSON`);
    }
    const found = violation(schema, body);
    if (found) throw new BridgeError("contract_mismatch", `${id} ${forwarded.status}: ${found}`);
  }
  return { status: forwarded.status, body } as Answer<Id>;
}
