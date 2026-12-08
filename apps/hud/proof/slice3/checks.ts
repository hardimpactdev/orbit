export const gateway = "http://10.44.0.7:8452";
export const realtime = "ws://10.44.0.7:8453";

export type Row = Record<string, unknown>;
type Evidence = Row;
type Result = { name: string; status: "pass"; evidence: Evidence }
  | { name: string; status: "fail"; error: string };

export class ProofFailure extends Error {}

export function requireThat(condition: unknown, detail: string): asserts condition {
  if (!condition) throw new ProofFailure(detail);
}

export function errorCode(error: unknown): string {
  const code = error instanceof Error && "code" in error ? error.code : undefined;
  return typeof code === "string" && /^[A-Z0-9_]+$/.test(code) ? code : "request failed";
}

export async function check(name: string, run: () => Promise<Evidence>): Promise<Result> {
  try {
    return { name, status: "pass", evidence: await run() };
  } catch (error) {
    // Transport errors can include a URL with an HMR token. Only publish deliberate diagnostics.
    return { name, status: "fail", error: error instanceof ProofFailure ? error.message : errorCode(error) };
  }
}

type Envelope<T> = {
  data: T;
  meta?: { next_cursor: string | null };
  error?: { code: string; details?: Record<string, unknown> };
};

export async function request<T = Row>(path: string, options: RequestInit = {}, timeout = 8_000) {
  const response = await fetch(`${gateway}/api/v1${path}`, {
    ...options,
    redirect: "error",
    signal: AbortSignal.timeout(timeout),
  });
  let body: Envelope<T>;
  try {
    body = await response.json() as Envelope<T>;
  } catch {
    throw new ProofFailure(`${options.method ?? "GET"} ${path} returned HTTP ${response.status} without a JSON envelope`);
  }
  return { response, body };
}

export async function read<T = Row>(path: string, options?: RequestInit, timeout?: number): Promise<T> {
  const { response, body } = await request<T>(path, options, timeout);
  requireThat(response.status === 200 && body.data !== undefined,
    `${options?.method ?? "GET"} ${path} returned HTTP ${response.status} (${body.error?.code ?? "missing data"})`);
  return body.data;
}

export function queryPath(path: string, filters: Record<string, string>): string {
  return `${path}?${new URLSearchParams(filters)}`;
}

export async function page(path: string, filters: Record<string, string> = {}) {
  const url = queryPath(path, filters);
  const { response, body } = await request<Row[]>(url);
  const cursor = body.meta?.next_cursor;
  requireThat(response.status === 200 && Array.isArray(body.data), `GET ${url} returned HTTP ${response.status} or invalid rows`);
  requireThat(cursor === null || typeof cursor === "string" && cursor.length > 0, `GET ${url} omitted a valid next_cursor`);
  return { rows: body.data, cursor };
}

export function fields(row: Row, names: readonly string[], label: string) {
  requireThat(row && names.every((name) => Object.hasOwn(row, name)), `${label} omitted required fields`);
}

export function bounded<T>(promise: Promise<T>, ms: number, detail: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const deadline = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new ProofFailure(detail)), ms);
  });
  return Promise.race([promise, deadline]).finally(() => clearTimeout(timer));
}
