import type { ApiRequestDraft, FormRow } from "@/types";

export function sendsNoBody(method: string): boolean {
  return method === "GET" || method === "HEAD";
}

/** The body that goes out, exactly as the draft holds it; `null` when the request sends none. */
export function requestBody(
  draft: Pick<ApiRequestDraft, "method" | "bodyMode" | "body">,
): string | null {
  if (sendsNoBody(draft.method) || draft.bodyMode === "none" || draft.body === "") return null;
  return draft.body;
}

// A form is edited as rows, and `body` stays its only text: it is what is saved and sent. A row
// that is off has no place in it, so the draft's `form` keeps the rows as they were edited, for as
// long as the page lives.

/** The encoded fields of a form's body. */
const fields = (body: string) => body.split("&").filter((field) => field !== "");

function decode(field: string) {
  // The "&" keeps a leading "?", which `URLSearchParams` would drop.
  const [[name, value]] = [...new URLSearchParams(`&${field}`)];
  return { name, value };
}

const encode = (text: string) => new URLSearchParams([["", text]]).toString().slice(1);

/** A row as it goes out. Decoding is not always undone by encoding (`%20`, `%E9`, a name without
 * "="), so what still says the same as the field it was read from stays as it stood there. */
function encoded({ name, value, field }: FormRow): string {
  if (field === undefined) return `${encode(name)}=${encode(value)}`;
  const read = decode(field);
  if (read.name === name && read.value === value) return field;
  const [readName, ...readValue] = field.split("=");
  return [
    read.name === name ? readName : encode(name),
    read.value === value ? readValue.join("=") : encode(value),
  ].join("=");
}

/** An empty row waits for its name, unless the body was read with a field that is empty. */
const inBody = (row: FormRow) =>
  row.enabled && (row.name !== "" || row.value !== "" || row.field === "=");

/** The body that a form's rows make. */
export function formBody(rows: readonly FormRow[]): string {
  return rows.filter(inBody).map(encoded).join("&");
}

/** A form's rows. When the body was changed elsewhere it decides, and only rows that are off are
 * kept. */
export function formRows({
  body,
  form,
}: Pick<ApiRequestDraft, "body" | "form">): readonly FormRow[] {
  const sent = fields(body);
  if (formBody(form) === sent.join("&")) return form;
  const off = form.filter((row) => !row.enabled);
  return [
    ...sent.map((field, index) => ({
      id: `form-${index}`,
      ...decode(field),
      enabled: true,
      field,
    })),
    ...off.map((row, index) => ({ ...row, id: `off-${index}` })),
  ];
}
