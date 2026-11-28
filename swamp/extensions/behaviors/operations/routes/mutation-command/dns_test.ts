import { assertEquals, assertThrows } from "jsr:@std/assert@1.0.19";
import { mergeDns } from "./dns.ts";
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

Deno.test("a LAN Route withdrawal drops the requester map it empties, as the Gateway render and merge_dns do", async () => {
    // The fixture is merge_dns's output for the same withdrawal: both writers must leave the same canonical catalog.
    const fixture = JSON.parse(await Deno.readTextFile(new URL("../../../../../../apps/gateway/tests/Fixtures/PrivateDns/swamp-lan-withdrawal-catalog.json", import.meta.url)));
    const records = "# Managed by Orbit.\nhost-record=lan.example,10.44.0.7\nhost-record=other.example,10.44.0.8\n";
    const before = { records, catalog: JSON.stringify({ records: { "lan.example": "10.44.0.7" }, overrides: { "10.44.0.9": { "lan.example": "192.168.1.7" } } }) };
    const after = { records: "# Managed by Orbit.\nhost-record=other.example,10.44.0.8\n", catalog: JSON.stringify({ records: {}, overrides: { "10.44.0.9": {} } }) };
    const written = JSON.parse(mergeDns(before, after, { records, catalog: fixture.live_before }).catalog);

    assertEquals(written.overrides, {});
    assertEquals(written, JSON.parse(fixture.written));
});

Deno.test("a requester map that the withdrawal and a retired answer leave empty goes, and a non-empty sibling stays", async () => {
    // The fixture is mergeDns's output for a LAN Route's withdrawal while withdrawRetired removes the same requester's stale
    // Process answer: the requester the after state still names with no answer leaves no `{}` behind.
    const fixture = JSON.parse(await Deno.readTextFile(new URL("../../../../../../apps/gateway/tests/Fixtures/PrivateDns/swamp-lan-retired-catalog.json", import.meta.url)));
    const live = { records: fixture.before.records, catalog: fixture.live_before };
    const written = JSON.parse(mergeDns(fixture.before, fixture.after, live).catalog);

    assertEquals(written.overrides, { "10.44.0.10": { "kept.example": "192.168.1.5" } });
    assertEquals(written, JSON.parse(fixture.written));
});
