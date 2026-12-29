import type { ApiRequestDraft, KeyValueRow } from "@/types";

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

type Form = Pick<ApiRequestDraft, "body" | "form">;

/** The encoded fields of a form's body. */
const fields = (body: string) => body.split("&").filter((field) => field !== "" && field !== "=");

const inBody = (row: KeyValueRow) => row.enabled && (row.name !== "" || row.value !== "");

/** A form's rows. When the body was changed elsewhere it decides, and only rows that are off are
 * kept. */
export function formRows({ body, form }: Form): readonly KeyValueRow[] {
  const sent = fields(body).map((field, index) => {
    // The "&" keeps a leading "?", which `URLSearchParams` would drop.
    const [[name, value]] = [...new URLSearchParams(`&${field}`)];
    return { id: `form-${index}`, name, value, enabled: true };
  });
  const on = form.filter(inBody);
  const same =
    on.length === sent.length &&
    on.every((row, index) => row.name === sent[index].name && row.value === sent[index].value);
  if (same) return form;
  const off = form.filter((row) => !row.enabled);
  return [...sent, ...off.map((row, index) => ({ ...row, id: `off-${index}` }))];
}

/** The body that edited rows make. A field nobody changed keeps the bytes it had. */
export function formBody(draft: Form, rows: readonly KeyValueRow[]): string {
  const encoded = fields(draft.body);
  const before = new Map(
    formRows(draft)
      .filter(inBody)
      .map((row, index) => [row.id, { ...row, field: encoded[index] }]),
  );
  return rows
    .filter(inBody)
    .map((row) => {
      const old = before.get(row.id);
      if (old && old.name === row.name && old.value === row.value) return old.field;
      return new URLSearchParams([[row.name, row.value]]).toString();
    })
    .join("&");
}
