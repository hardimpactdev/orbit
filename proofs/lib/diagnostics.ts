// Never log command lines, input or stdout. Keep stderr and chains of causes,
// including secondary failures from cleanup, at the same redaction boundary.
const sensitive =
  /authorization|cookie|password|passwd|passphrase|secret|token|credential|bearer|session|environment|signature|(?:^|[_-])(?:key|seed|pem|grant|env)$|api[_-]?key|private[_-]?key/i;
const known = new Set<string>();
export function protect(value: string) {
  if (value) known.add(value);
}

export function scrub(text: string) {
  text = text.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "");
  for (const value of known) text = text.replaceAll(value, "[redacted]");
  return text
    .replace(/-----BEGIN [^-]+-----[\s\S]*?(?:-----END [^-]+-----|$)/g, "[redacted]")
    .replace(/(\b\w+:\/\/)[^\s/]+@/g, "$1[redacted]@")
    .replace(/\b((?:set-)?cookie):[^\n]*/gi, "$1: [redacted]")
    .replace(/(--(?:password|token|secret|api-key)\s+)(?:"[^"]*"|'[^']*'|\S+)/gi, "$1[redacted]")
    .replace(/\b(Bearer|Basic)\s+["']?[^\s"',;]+/gi, "$1 [redacted]")
    .replace(
      /(\b[\w.-]*(?:authorization|cookie|passw(?:or)?d|passphrase|secret|token|credential|key|seed|grant|signature|session)[\w.-]*["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s&,;]+)/gi,
      "$1[redacted]",
    )
    .replace(/\b(?:gh[pousr]_|github_pat_|eyJ)[\w.-]+/g, "[redacted]");
}

export function diagnostic(error: unknown): string {
  if (!(error instanceof Error))
    return error && typeof error === "object" ? serialize(error) : scrub(String(error));
  const causes = error instanceof AggregateError ? error.errors : [];
  // A matcher's stack can lack the comparison that failed.
  const stack = error.stack ?? "";
  return [
    scrub(stack.includes(error.message) ? stack : error.message + "\n" + stack),
    ...causes.map(diagnostic),
    ...(error.cause ? [diagnostic(error.cause)] : []),
  ].join("\n");
}

export function serialize(value: unknown) {
  return JSON.stringify(value, (key, v) => {
    if (sensitive.test(key)) return "[redacted]";
    if (v instanceof Error) return diagnostic(v);
    return typeof v === "string" ? scrub(v) : v;
  });
}

export async function withCleanup<T>(work: () => Promise<T>, cleanup: () => unknown): Promise<T> {
  let primary;
  try {
    return await work();
  } catch (error) {
    primary = error;
    throw error;
  } finally {
    try {
      await cleanup();
    } catch (error) {
      if (!primary) throw error;
      throw new AggregateError([primary, error], "proof and cleanup failed");
    }
  }
}
