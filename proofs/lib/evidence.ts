// Project public replies onto the fields used for evidence. Never persist
// arbitrary operation input, errors, headers, grants or guest output.
export function operationFact({ id, kind, status, result }: any) {
  return {
    id,
    kind,
    status,
    rule_id: result?.rule_id,
    outcome: result?.outcome,
    drift: result?.drift,
  };
}
export function ruleFact({ id, label, port, protocol, action, source, status, drift }: any) {
  return { id, label, port, protocol, action, source, status, drift };
}

export function timings(
  start: number,
  admitted: number,
  terminal: number,
  effect: number,
  verified: number,
) {
  return {
    admission_ms: admitted - start,
    terminal_ms: terminal - start,
    effect_ms: effect - start,
    verify_ms: verified - start,
  };
}
