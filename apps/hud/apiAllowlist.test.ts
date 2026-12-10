import { describe, expect, test } from "bun:test";
import { REALTIME_AUTH_PATH, isHudReadPath } from "./apiAllowlist";

describe("HUD API allowlist", () => {
  test("allows the reads the fleet panel makes", () => {
    for (const path of [
      "/api/v1/gateway/status",
      "/api/v1/nodes",
      "/api/v1/instances",
      "/api/v1/routes",
      "/api/v1/processes",
      "/api/v1/operations",
      "/api/v1/activities",
      "/api/v1/realtime",
      "/api/v1/operations/0b9f2c1e-6a44-4a57-9d0e-3f1c2b7a8d90",
      "/api/v1/processes/42/logs",
    ]) {
      expect(isHudReadPath(path)).toBe(true);
    }
  });

  test("refuses secrets, other records and paths that only look like an allowed one", () => {
    for (const path of [
      "/api/v1/github/token",
      "/api/v1/metrics/credentials",
      "/api/v1/nodes/web/credentials",
      "/api/v1/nodes/web",
      "/api/v1/conn/environments/env/session",
      "/api/v1/openapi.json",
      REALTIME_AUTH_PATH,
      "/api/v1/nodes/",
      "/api/v1/nodesx",
      "/api/v2/nodes",
      "/api/v1/operations/not-a-uuid",
      "/api/v1/operations/0b9f2c1e-6a44-4a57-9d0e-3f1c2b7a8d90/extra",
      "/api/v1/processes/42/logs/extra",
      "/api/v1/processes/0/logs",
      "/api/v1/processes/%2e%2e/logs",
      "/api/v1/processes/42%2Flogs",
    ]) {
      expect(isHudReadPath(path)).toBe(false);
    }
  });
});
