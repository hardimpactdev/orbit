import { expect, test } from "bun:test";
import { formatSeconds, secondsSince } from "@/lib/format";
import { isMismatched, isUp } from "@/lib/process";
import type { OrbitProcess } from "@/types";

const p = (desired_state: string, runtime_status: string | null) =>
  ({ id: 1, node: "n", instance_id: null, name: "q", runtime: "systemd", desired_state, status: "active", runtime_status }) as OrbitProcess;

test("a systemd unit that is active is up and as desired", () => {
  expect(isUp(p("running", "active"))).toBe(true);
  expect(isMismatched(p("running", "active"))).toBe(false);
  expect(isMismatched(p("running", "failed"))).toBe(true);
  expect(isMismatched(p("stopped", "inactive"))).toBe(false);
  expect(isMismatched(p("stopped", "active"))).toBe(true);
  expect(isMismatched(p("running", null))).toBe(false);
});

test("durations read as people say them", () => {
  expect(formatSeconds(7)).toBe("7s");
  expect(formatSeconds(0.42)).toBe("0.4s");
  expect(formatSeconds(253)).toBe("4m 13s");
  expect(formatSeconds(7322)).toBe("2h 2m");
  expect(secondsSince("2026-12-07T15:00:00Z", Date.parse("2026-12-07T15:00:42Z"))).toBe(42);
  expect(secondsSince(null)).toBeNull();
});
