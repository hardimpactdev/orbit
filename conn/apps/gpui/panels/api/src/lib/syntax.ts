import json from "highlight.js/lib/languages/json";
import xml from "highlight.js/lib/languages/xml";
import { createLowlight } from "lowlight";

import type { ApiHeader } from "@/types";

export type Language = "json" | "xml";

/** A longer text stays plain: colouring it would hold up the page. */
export const COLOUR_LIMIT = 250_000;

const grammars = createLowlight({ json, xml });

/** `text` cut into coloured pieces. Together they are always exactly `text`, valid or not. */
export function highlight(language: Language, text: string) {
  return grammars.highlight(language, text).children;
}

export function contentType(headers: readonly ApiHeader[]): string {
  return headers.find((header) => header.name.toLowerCase() === "content-type")?.value ?? "";
}

/** What a text of this content type is coloured as; `null` leaves it plain. */
export function textLanguage(type: string, text: string): Language | null {
  if (text.length > COLOUR_LIMIT) return null;
  if (/html|xml/.test(type)) return "xml";
  return type.includes("json") ? "json" : null;
}
