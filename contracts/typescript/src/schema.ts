// Types and a runtime check derived from the exported OpenAPI slice. Nothing here restates a wire
// shape: each type is computed from `document`, so a changed export changes the types.
//
// Only the JSON Schema keywords the exported schemas use are understood. Any other keyword
// becomes `Unsupported<keyword>`, which no JSON value satisfies, so a document that starts using
// one fails type checking instead of widening to `unknown`. A schema of annotations alone (such
// as `Operation.result`, which a `node.action` may answer as an array) is any JSON value: `Json`,
// never `unknown`.
import { document, scope } from "../gateway-bridge.export.ts";

type Doc = typeof document;
type Components = Doc["components"];
type Schemas = Components extends { schemas: infer S } ? S : {};
type Responses = Components extends { responses: infer R } ? R : {};

declare const unsupported: unique symbol;
/** A schema construct this contract does not understand. No JSON value is assignable to it. */
export type Unsupported<What> = { readonly [unsupported]: What };

type Annotation = "description" | "format" | "example" | "examples" | "title";

/** Any JSON value. */
export type Json = null | boolean | number | string | readonly Json[] | { readonly [key: string]: Json };
type Keyword = Annotation | "type" | "enum" | "properties" | "required" | "additionalProperties" | "items" | "oneOf" | "$ref";

/** The TypeScript type of the JSON values `S` accepts. */
export type FromSchema<S> = [Exclude<keyof S, Keyword>] extends [never]
  ? Shape<S>
  : Unsupported<Exclude<keyof S, Keyword>>;

type Shape<S> = S extends { $ref: infer R }
  ? FromSchema<Resolve<R>>
  : S extends { oneOf: infer L extends readonly unknown[] }
    ? OneOf<L[number]>
    : S extends { enum: infer E extends readonly unknown[] }
      ? E[number]
      : S extends { type: infer T }
        ? ByType<S, T extends readonly unknown[] ? T[number] : T>
        : [Exclude<keyof S, Annotation>] extends [never]
          ? Json
          : Unsupported<"a schema without type, enum, oneOf or $ref">;

type OneOf<U> = U extends unknown ? FromSchema<U> : never;

type Resolve<R> = R extends `#/components/schemas/${infer N}`
  ? N extends keyof Schemas
    ? Schemas[N]
    : Unsupported<R>
  : Unsupported<R>;

type ByType<S, T> = T extends "string"
  ? string
  : T extends "integer" | "number"
    ? number
    : T extends "boolean"
      ? boolean
      : T extends "null"
        ? null
        : T extends "array"
          ? S extends { items: infer I }
            ? readonly FromSchema<I>[]
            : Unsupported<"an array without items">
          : T extends "object"
            ? ObjectOf<S>
            : Unsupported<T>;

type Props<S> = S extends { properties: infer P } ? P : {};
type Required<S> = S extends { required: infer R extends readonly string[] } ? R[number] : never;
type Extra<S> = S extends { additionalProperties: true }
  ? { readonly [key: string]: unknown }
  : S extends { additionalProperties: infer A }
    ? Unsupported<{ additionalProperties: A }>
    : {};
type Flat<T> = { [K in keyof T]: T[K] } & {};
type ObjectOf<S> = Flat<
  { readonly [K in keyof Props<S> & Required<S>]: FromSchema<Props<S>[K]> } & {
    readonly [K in Exclude<keyof Props<S>, Required<S>>]?: FromSchema<Props<S>[K]>;
  } & Extra<S>
>;

type Paths = Doc["paths"];
type OperationOf<Id> = {
  [P in keyof Paths]: {
    [M in keyof Paths[P]]: Paths[P][M] extends { operationId: Id } ? Paths[P][M] : never;
  }[keyof Paths[P]];
}[keyof Paths];

/** Operations a panel may call through the scoped bridge. */
export type EligibleOperationId = keyof typeof scope.eligible;
/** Operations the bridge contract refuses. Their schemas are not exported. */
export type DeniedOperationId = keyof typeof scope.denied;

type ResponseOf<R> = R extends { $ref: `#/components/responses/${infer N}` }
  ? N extends keyof Responses
    ? Responses[N]
    : Unsupported<R>
  : R;
type BodyOf<R> = ResponseOf<R> extends { content: { "application/json": { schema: infer S } } }
  ? FromSchema<S>
  : undefined;
type StatusMap<Id> = OperationOf<Id> extends { responses: infer R } ? R : never;

/** Every documented answer of `Id`, as `{ status, body }`. */
export type Answer<Id extends EligibleOperationId> = {
  [S in keyof StatusMap<Id>]: S extends `${infer N extends number}`
    ? { readonly status: N; readonly body: BodyOf<StatusMap<Id>[S]> }
    : never;
}[keyof StatusMap<Id>];

/** The answer of `Id` with status `S`. */
export type AnswerWith<Id extends EligibleOperationId, S extends number> = Extract<Answer<Id>, { status: S }>;

type ParameterList<Id> = OperationOf<Id> extends { parameters: infer L extends readonly unknown[] } ? L[number] : never;
/** The path parameters of `Id`, each a string. Query parameters are not part of the pilot. */
export type PathParams<Id extends EligibleOperationId> = Flat<{
  readonly [P in Extract<ParameterList<Id>, { in: "path" }> as P extends { name: infer N extends string } ? N : never]: string;
}>;

// Runtime: the same keywords, read from the same exported schemas.

type SchemaNode = { readonly [key: string]: unknown };

const annotations = new Set<string>(["description", "format", "example", "examples", "title"]);
const keywords = new Set<string>([
  ...annotations,
  "type", "enum", "properties", "required", "additionalProperties", "items", "oneOf", "$ref",
]);

function component(ref: string): SchemaNode {
  const match = /^#\/components\/(schemas|responses)\/([^/]+)$/.exec(ref);
  const section = match ? (document.components as Record<string, Record<string, SchemaNode> | undefined>)[match[1]!] : undefined;
  const node = match ? section?.[match[2]!] : undefined;
  if (!node) throw new Error(`unresolved ${ref}`);
  return node;
}

function typeOf(value: unknown): string {
  if (value === null) return "null";
  if (Array.isArray(value)) return "array";
  if (typeof value === "number") return Number.isInteger(value) ? "integer" : "number";
  return typeof value;
}

/**
 * The first place `value` breaks `schema`, as a JSON pointer and the expectation, or null.
 * Messages never include the value itself, so an answer's contents cannot reach a log.
 */
export function violation(schema: SchemaNode, value: unknown, at = ""): string | null {
  for (const key of Object.keys(schema)) {
    if (!keywords.has(key)) return `${at || "/"}: unsupported schema keyword ${key}`;
  }
  if (typeof schema.$ref === "string") return violation(component(schema.$ref), value, at);
  if (Array.isArray(schema.oneOf)) {
    const matches = schema.oneOf.filter((s) => violation(s as SchemaNode, value, at) === null).length;
    return matches === 1 ? null : `${at || "/"}: expected exactly one of ${schema.oneOf.length} shapes, matched ${matches}`;
  }
  if (Array.isArray(schema.enum)) {
    return schema.enum.includes(value as Json) ? null : `${at || "/"}: expected one of ${schema.enum.join(", ")}`;
  }
  // Annotations alone: any JSON value.
  if (Object.keys(schema).every((key) => annotations.has(key))) return null;
  const types = Array.isArray(schema.type) ? (schema.type as string[]) : typeof schema.type === "string" ? [schema.type] : null;
  if (!types) return `${at || "/"}: schema has no type`;
  const actual = typeOf(value);
  if (!types.includes(actual) && !(actual === "integer" && types.includes("number"))) {
    return `${at || "/"}: expected ${types.join(" or ")}, got ${actual}`;
  }
  if (actual === "array") {
    if (!schema.items) return `${at || "/"}: array schema without items`;
    const items = value as unknown[];
    for (let i = 0; i < items.length; i++) {
      const found = violation(schema.items as SchemaNode, items[i], `${at}/${i}`);
      if (found) return found;
    }
  }
  if (actual === "object") {
    const object = value as Record<string, unknown>;
    const props = (schema.properties ?? {}) as Record<string, SchemaNode>;
    for (const name of (schema.required ?? []) as string[]) {
      if (!Object.hasOwn(object, name)) return `${at}/${name}: required`;
    }
    for (const [name, sub] of Object.entries(props)) {
      if (!Object.hasOwn(object, name)) continue;
      const found = violation(sub, object[name], `${at}/${name}`);
      if (found) return found;
    }
    if (schema.additionalProperties !== undefined && schema.additionalProperties !== true) {
      return `${at || "/"}: unsupported additionalProperties`;
    }
  }
  return null;
}

/** The documented answer schemas of an eligible operation by status, or null for no body. */
export function answerSchemas(id: EligibleOperationId): ReadonlyMap<number, SchemaNode | null> {
  const { path, method } = scope.eligible[id];
  const item = (document.paths as Record<string, Record<string, { responses: Record<string, SchemaNode> }>>)[path];
  const op = item?.[method.toLowerCase()];
  if (!op) throw new Error(`${id} is not in the export`);
  const out = new Map<number, SchemaNode | null>();
  for (const [status, raw] of Object.entries(op.responses)) {
    const response = typeof raw.$ref === "string" ? component(raw.$ref) : raw;
    const content = response.content as Record<string, { schema?: SchemaNode }> | undefined;
    out.set(Number(status), content?.["application/json"]?.schema ?? null);
  }
  return out;
}
