import { assertEquals, assertThrows } from "jsr:@std/assert@1.0.19";
import { canonicalCatalog, mergeDns } from "./dns.ts";
const snapshot = (moving: string, other: string, extra = false) => ({
    records:
        `# Managed by Orbit.\nhost-record=moving.test,${moving}\nhost-record=other.test,${other}\n${
            extra ? "host-record=added.test,10.0.0.4\n" : ""
        }`,
    catalog: JSON.stringify({
        records: {
            "moving.test": moving,
            "other.test": other,
            ...(extra ? { "added.test": "10.0.0.4" } : {}),
        },
        suffixes: {},
        overrides: { "node:9": { "moving.test": moving, "other.test": other } },
        requesters: { "10.0.0.9": 9, ...(extra ? { "10.0.0.10": 10 } : {}) },
    }),
});
Deno.test("DNS forward, restore and repeated composition retain unrelated current hosts and requesters", () => {
    const before = snapshot("10.0.0.1", "10.0.0.2"),
        after = snapshot("10.0.0.3", "10.0.0.2"),
        current = snapshot("10.0.0.1", "10.0.0.8", true);
    const forward = mergeDns(before, after, current, [before, after]);
    assertEquals(JSON.parse(forward.catalog).records, {
        "moving.test": "10.0.0.3",
        "other.test": "10.0.0.8",
        "added.test": "10.0.0.4",
    });
    assertEquals(JSON.parse(forward.catalog).requesters["10.0.0.10"], 10);
    const restored = mergeDns(before, before, forward, [before, after]);
    assertEquals(JSON.parse(restored.catalog), JSON.parse(current.catalog));
    assertEquals(mergeDns(before, after, forward, [before, after]), forward);
    assertThrows(() =>
        mergeDns(before, after, snapshot("10.0.0.99", "10.0.0.2"), [
            before,
            after,
        ])
    );
});

Deno.test("PHP empty-map arrays preserve unrelated concurrent catalog entries", () => {
    const empty = { records: [], suffixes: [], overrides: [], requesters: [] };
    const before = {
        records: "# Managed by Orbit.\n",
        catalog: JSON.stringify(empty),
    };
    const after = {
        ...before,
        catalog: JSON.stringify({
            ...empty,
            suffixes: { "new.test": "10.0.0.1" },
            overrides: { "node:9": { "new.test": "10.0.0.1" } },
        }),
    };
    const current = {
        ...before,
        catalog: JSON.stringify({
            ...empty,
            suffixes: { "other.test": "10.0.0.2" },
            overrides: { "node:10": { "other.test": "10.0.0.2" } },
        }),
    };
    const result = JSON.parse(
        mergeDns(before, after, current, [before, after]).catalog,
    );
    assertEquals(result.suffixes, {
        "other.test": "10.0.0.2",
        "new.test": "10.0.0.1",
    });
    assertEquals(result.overrides["node:10"], { "other.test": "10.0.0.2" });
});

Deno.test("a removed Node's requester goes even when a stale id from a reused address holds it", () => {
    const catalog = (requesters: Record<string, number>) =>
        JSON.stringify({
            records: {},
            suffixes: {},
            overrides: {},
            requesters,
        });
    const state = (requesters: Record<string, number>) => ({
        records: "# Managed by Orbit.\n",
        catalog: catalog(requesters),
    });
    const before = state({ "10.44.0.129": 227, "10.44.0.15": 209 }),
        after = state({ "10.44.0.15": 209 }),
        current = state({
            "10.44.0.129": 202,
            "10.44.0.15": 209,
            "10.44.0.131": 207,
        });
    const removed =
        JSON.parse(mergeDns(before, after, current, [before, after]).catalog)
            .requesters;
    assertEquals(removed, { "10.44.0.15": 209, "10.44.0.131": 207 });
    const added =
        JSON.parse(mergeDns(after, before, current, [after, before]).catalog)
            .requesters;
    assertEquals(
        added["10.44.0.129"],
        227,
        "an added Node replaces the stale id on its address",
    );
});

Deno.test("a retired requester answer that both snapshots omit leaves the live catalog only while it holds the retired address", () => {
    const state = (overrides: Record<string, Record<string, string>>) => ({
        records: "# Managed by Orbit.\n",
        catalog: JSON.stringify({
            records: {},
            suffixes: { prod: "10.44.0.4" },
            overrides,
            requesters: {},
        }),
    });
    const snapshot = state({ "node:9": { "kept.prod": "192.168.1.4" } });
    const live = state({
        "node:9": {
            "kept.prod": "192.168.1.4",
            "sync.example.com": "192.168.1.4",
        },
        "node:10": { "sync.example.com": "192.168.1.4" },
    });
    const retired = {
        "node:9": { "sync.example.com": "192.168.1.4" },
        "node:10": { "sync.example.com": "192.168.1.4" },
    };
    // Without the retired list the three-way merge keeps the stale answer.
    assertEquals(
        JSON.parse(mergeDns(snapshot, snapshot, live).catalog).overrides
            ["node:9"]["sync.example.com"],
        "192.168.1.4",
    );
    const merged = mergeDns(snapshot, { ...snapshot, retired }, live);
    assertEquals(JSON.parse(merged.catalog).overrides, {
        "node:9": { "kept.prod": "192.168.1.4" },
    });
    // An answer that changed since, or that the snapshot wants, stays.
    const moved = state({ "node:9": { "sync.example.com": "192.168.1.99" } });
    assertEquals(
        JSON.parse(mergeDns(snapshot, { ...snapshot, retired }, moved).catalog)
            .overrides["node:9"]["sync.example.com"],
        "192.168.1.99",
    );
    const wanted = state({ "node:9": { "sync.example.com": "192.168.1.4" } });
    assertEquals(
        JSON.parse(mergeDns(wanted, { ...wanted, retired }, wanted).catalog)
            .overrides["node:9"]["sync.example.com"],
        "192.168.1.4",
    );
});

Deno.test("mergeDns writes the Gateway's canonical catalog, byte for byte as merge_dns, whatever order the live file had", async () => {
    // The fixtures merge_dns wrote: a requesters-first live file, a records-first one, a LAN Route's withdrawal, and one that retires
    // an answer of the same requester while a non-empty sibling stays.
    for (const name of ["swamp-requesters-first-catalog", "swamp-withdrawal-plan-catalog", "swamp-lan-withdrawal-catalog", "swamp-lan-retired-catalog"]) {
        const fixture = JSON.parse(await Deno.readTextFile(new URL(`../../../../../../apps/gateway/tests/Fixtures/PrivateDns/${name}.json`, import.meta.url)));
        const written = mergeDns(fixture.before, fixture.after, { records: fixture.before.records, catalog: fixture.live_before }).catalog;
        assertEquals(written, fixture.written, name);
        assertEquals(written, canonicalCatalog(JSON.parse(fixture.gateway_render)), name);
    }
});
