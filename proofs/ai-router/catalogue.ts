import { expect } from "bun:test";
import { request, type Body } from "../lib/api";
import type { Routes, stub } from "../lib/fixture";
import { until, type World } from "../lib/incus";
import type { instances } from "../lib/instances";

type Steps = ReturnType<typeof instances>;
type Refusal = Parameters<Steps["refuse"]>[0][number];
export const router = "/ai-router";
const models = router + "/models";

// A router whose one account offers these models, as CLIProxyAPI's management API lists them.
export const offers = (provider: string, list: object[], definitions: object[] = []): Routes => ({
  "GET /v8/management/credentials": { body: { files: [{ name: "proof.json", provider, label: "synthetic-account" }] } },
  "GET /v8/management/credentials/models?name=proof.json": { body: { models: list } },
  [`GET /v8/management/routing/model-definitions/${provider}`]: { body: { channel: provider, models: definitions } },
  "*": { body: {} },
});
const plain = (...ids: string[]) => offers("codex", ids.map((id) => ({ id })));

// The catalogue and what is released stand beside `data`, so these replies are read whole.
export function modelCalls(w: World) {
  const send = (method: string, path: string, body?: Body) => {
    const reply = request(w, path, method, body);
    expect([method, path, reply.status]).toEqual([method, path, 200]);
    return JSON.parse(reply.text);
  };
  return {
    list: () => send("GET", models),
    pin: (model: string | null) => send("PATCH", models, { provider: "codex", family: "astra", model }).catalog,
    release: (model: string) => send("POST", models + "/release", { provider: "codex", family: "astra", model }),
  };
}

export async function catalogue(w: World, { ok, refuse, quiet }: Steps, proxy: ReturnType<typeof stub>) {
  const disabled = (method: string, path: string): Refusal => [409, "ai_router.disabled", method, path];
  const absent = (method: string, path: string): Refusal => [404, "resource.not_found", method, path];
  const switches = (account: string) => ["enable", "disable"].map((action) => `${router}/accounts/${account}/${action}`);
  const body = { cliproxy_url: proxy.url, cliproxy_management_key: "proof-management-key" };
  const setup = () => quiet(() => ok("POST", router, body)).data;
  const destroy = () => expect(quiet(() => ok("DELETE", router)).data.enabled).toBe(false);

  expect(ok("GET", router).data).toMatchObject({ enabled: false, hostname: "collector.ai-router.test" });
  refuse([
    ...[router + "/providers", router + "/providers/openai", models, "/usage"].map((path) => disabled("GET", path)),
    ...switches("acc-missing").map((path) => disabled("POST", path)),
    [422, "validation_failed", "POST", router, { ...body, cliproxy_url: "https://user:secret@router.example.test" }],
  ]);
  proxy.answer({ "*": { body: {} } });
  expect(setup().enabled).toBe(true);
  expect(ok("GET", router + "/providers").data).toBeArray();
  expect(JSON.parse(request(w, "/usage").text).providers).toBeArray();
  refuse([absent("GET", router + "/providers/no-such-provider"), ...switches("no-such-account").map((path) => absent("POST", path))]);
  destroy();

  // A newer model appears in the catalogue at once, and is used only once somebody releases it.
  const { list, pin, release } = modelCalls(w);
  const astra = () => list().catalog?.families?.find((family: any) => family.family === "astra");
  const [old, next] = ["gpt-5.9-astra", "gpt-5.10-astra"];
  const definitions = [
    { id: next, context_length: 272000, thinking: { levels: ["low", "medium", "high", "xhigh"], modes: ["ultra"] } },
    { id: old, thinking: { levels: ["low", "medium", "high"] } },
  ];
  const collected = async (routes: Routes, check: (family: any) => boolean) => {
    proxy.answer(routes);
    setup();
    await until("the router's models", 40, () => check(astra()), true);
  };
  await collected(plain(old, "gpt-5.9-terra"), (family) => family.latest === old);
  expect([astra(), list().released]).toEqual([expect.objectContaining({ latest: old, effective: null, pin: null }), {}]);
  expect(release(old).released).toEqual({ codex: { astra: old } });
  await collected(offers("codex", [{ id: old }, { id: next, display_name: "GPT-5.10 Astra" }, { id: "gpt-5.9-terra" }], definitions), (family) => family.latest === next);
  expect(astra()).toMatchObject({ latest: next, effective: old, pin: null });
  const model = list().catalog.models.find((row: any) => row.id === next);
  expect(model).toMatchObject({ display_name: "GPT-5.10 Astra", version: "5.10", legacy: true, effort_levels: ["low", "medium", "high", "xhigh"], context_window: 272000 });
  const bad = (body: object, path = models + "/release", method = "POST"): Refusal => [422, "validation.failed", method, path, { provider: "codex", family: "astra", ...body }];
  refuse(
    [
      bad({ model: "gpt-5.11-astra" }), bad({ model: "gpt-5.9-terra" }), bad({ provider: "claude", family: "opus", model: old }), bad({ model: null }), bad({}),
      bad({ model: "gpt-5.11-astra" }, models, "PATCH"), bad({ family: "unknown", model: null }, models, "PATCH"), bad({}, models, "PATCH"),
    ],
    () => [list().catalog, list().released],
  );
  // A release under a pin is remembered and changes nothing until the pin goes.
  const held = pin(old);
  expect(held.families.find((family: any) => family.family === "astra")).toMatchObject({ pin: old, effective: old, latest: next });
  expect(pin(old)).toEqual(held);
  const under = release(next);
  expect([under.catalog, under.released]).toEqual([held, { codex: { astra: next } }]);
  const free = pin(null);
  expect(free.revision).toBeGreaterThan(held.revision);
  expect(astra()).toMatchObject({ pin: null, effective: next });
  expect(release(next).catalog).toEqual(free);
  // A released version the router lost makes its family unavailable, and comes back with it.
  release(old);
  await collected(plain(next, "gpt-5.9-terra"), (family) => family.effective === null);
  expect(list().released).toEqual({ codex: { astra: old } });
  await collected(plain(old, next, "gpt-5.9-terra"), (family) => family.effective === old);
  destroy();
}
