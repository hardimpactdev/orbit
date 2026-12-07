import { describe, expect, test } from "bun:test";
import { ConnectInjector, natsWebSocketUrl } from "./natsRelay";

describe("ConnectInjector", () => {
  test("adds the token to CONNECT and passes the rest through", () => {
    const inj = new ConnectInjector("secret-token");
    const out = inj.push('CONNECT {"verbose":false,"protocol":1,"name":"orbit-hud"}\r\nPING\r\n');
    const [line, rest] = [out.slice(0, out.indexOf("\r\n")), out.slice(out.indexOf("\r\n") + 2)];
    expect(JSON.parse(line.replace(/^CONNECT /, ""))).toEqual({
      verbose: false,
      protocol: 1,
      name: "orbit-hud",
      auth_token: "secret-token",
    });
    expect(rest).toBe("PING\r\n");
    expect(inj.injected).toBe(true);
    expect(inj.push("SUB orbit.events.> 1\r\n")).toBe("SUB orbit.events.> 1\r\n");
  });

  test("waits for the whole CONNECT line across frames", () => {
    const inj = new ConnectInjector("t");
    expect(inj.push('CONNECT {"verbose":')).toBe("");
    expect(inj.push("false}\r\n")).toBe('CONNECT {"verbose":false,"auth_token":"t"}\r\n');
  });

  test("replaces credentials the page sent", () => {
    const out = new ConnectInjector("t").push('CONNECT {"user":"x","pass":"y","auth_token":"z"}\r\n');
    expect(out).toBe('CONNECT {"auth_token":"t"}\r\n');
  });

  test("refuses anything but CONNECT first", () => {
    expect(() => new ConnectInjector("t").push("PUB orbit.events.x 0\r\n\r\n")).toThrow("CONNECT");
  });
});

test("natsWebSocketUrl accepts only WebSocket listeners", () => {
  expect(natsWebSocketUrl("wss://gateway:4223")).toBe("wss://gateway:4223/");
  expect(() => natsWebSocketUrl("nats://gateway:4222")).toThrow("ORBIT_HUD_NATS_URL");
});
