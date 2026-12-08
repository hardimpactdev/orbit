import { describe, expect, test } from "bun:test";
import { allowRealtimeAuth, relayUpstream } from "./natsRelay";

describe("HUD realtime grant proxy", () => {
  const request = (origin?: string, site?: string) => {
    const headers = new Headers();
    if (origin) headers.set("origin", origin);
    if (site) headers.set("sec-fetch-site", site);
    return new Request("http://hud.test/api/v1/realtime/auth", { method: "POST", headers });
  };

  test("accepts a same-origin POST and the configured public origin behind a proxy", () => {
    expect(allowRealtimeAuth(request("http://hud.test", "same-origin"))).toBe(true);
    expect(allowRealtimeAuth(request("https://hud.test", "same-origin"), "https://hud.test")).toBe(true);
  });

  test("refuses a cross-site POST, a sibling origin and a missing Origin", () => {
    expect(allowRealtimeAuth(request("https://other.test", "cross-site"))).toBe(false);
    expect(allowRealtimeAuth(request("http://hud.test:5208"))).toBe(false);
    expect(allowRealtimeAuth(request("http://hud.test", "cross-site"))).toBe(false);
    expect(allowRealtimeAuth(request())).toBe(false);
  });

  test("only relays to a NATS WebSocket listener", () => {
    expect(relayUpstream("wss://gateway:4223")).toBe("wss://gateway:4223/");
    expect(relayUpstream("ws://gateway:4223")).toBe("ws://gateway:4223/");
    expect(() => relayUpstream("nats://gateway")).toThrow("WebSocket");
  });
});
