// The create test's traffic assertions are shared with its negative fixtures.
import assert from "node:assert/strict";
import type { probe } from "../lib/traffic";

export function checkConnection(fact: ReturnType<typeof probe>, open: boolean) {
  assert.equal(
    fact.output,
    open ? "connect=0" : "connect=124",
    `${fact.peer} -> ${fact.host}:${fact.port} expected ${open ? "open" : "timeout"}, observed ${fact.output}`,
  );
}
