import type { HTMLAttributes } from "react";
import "./DataSyntax.css";
import "./Pill.css";

/** What a pill is about: a state, or the kind of a value, in the colour that kind has in highlighted JSON. */
export type Tone = "neutral" | "success" | "info" | "warning" | "error" | "string" | "number" | "choice" | "object";

/** A word or a code that stands behind a name: a state, a hint, a type. */
export const Pill = ({ tone = "neutral", ...props }: HTMLAttributes<HTMLSpanElement> & { tone?: Tone }) => (
  <span {...props} className="tone-pill" data-tone={tone} />
);
