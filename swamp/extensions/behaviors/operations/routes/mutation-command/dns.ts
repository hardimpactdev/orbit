import { mergeSections } from "../publication-command/sections.ts";

function records(text: string): Map<string, string> {
    const result = new Map<string, string>();
    for (const line of text.split("\n")) {
        if (!line || line.startsWith("#")) continue;
        const match = /^(host-record)=([^,]+),.+$|^(address|local)=\/([^/]+)\//
            .exec(line);
        if (!match) throw new Error("dns.foreign_records");
        const key = `${match[1] ?? match[3]}:${match[2] ?? match[4]}`;
        if (result.has(key)) throw new Error("dns.duplicate_record");
        result.set(key, line);
    }
    return result;
}
const object = (value: unknown): value is Record<string, unknown> =>
    value !== null && typeof value === "object" && !Array.isArray(value);
/**
 * Requesters map a WireGuard address to its Node id; only the Gateway's Node registry
 * writes them. Task VMs reuse addresses, and a removal whose first attempt failed left
 * the old id behind, so a three-way check made every later removal on that address
 * conflict. A key this change touches takes the desired id; other keys stay.
 */
function requesters(before: unknown, after: unknown, current: unknown) {
    const map = (value: unknown) => object(value) ? value : {};
    const result = { ...map(current) };
    const [was, will] = [map(before), map(after)];
    for (const key of new Set([...Object.keys(was), ...Object.keys(will)])) {
        if (JSON.stringify(was[key]) === JSON.stringify(will[key])) continue;
        if (will[key] === undefined) delete result[key];
        else result[key] = will[key];
    }
    return result;
}
function catalog(
    before: unknown,
    after: unknown,
    current: unknown,
    alternatives: unknown[],
    top = false,
): unknown {
    // PHP serializes empty associative arrays as []; these catalog fields are maps.
    const normalize = (value: unknown) =>
        Array.isArray(value) && value.length === 0 ? {} : value;
    before = normalize(before);
    after = normalize(after);
    current = normalize(current);
    alternatives = alternatives.map(normalize);
    if (
        [before, after, current, ...alternatives].every((value) =>
            value === undefined || object(value)
        )
    ) {
        const maps = [before, after, current, ...alternatives].map((value) =>
            object(value) ? value : {}
        );
        const result: Record<string, unknown> = {};
        for (
            const key of new Set(maps.flatMap((value) => Object.keys(value)))
        ) {
            if (top && key === "requesters") {
                result[key] = requesters(
                    maps[0][key],
                    maps[1][key],
                    maps[2][key],
                );
                continue;
            }
            const value = catalog(
                maps[0][key],
                maps[1][key],
                maps[2][key],
                maps.slice(3).map((row) => row[key]),
            );
            // A nested map the merge leaves empty, such as a requester's overrides after its last answer goes, is dropped as the
            // Gateway's render omits it: an empty map answers nothing, so DNS answers are unchanged and only the bytes normalise.
            // A top-level section stays, empty or not.
            if (value !== undefined && (top || !(object(value) && Object.keys(value).length === 0))) result[key] = value;
        }
        return result;
    }
    const map = (value: unknown) =>
        new Map(value === undefined ? [] : [["value", value]]);
    return mergeSections(
        map(before),
        map(after),
        map(current),
        "dns",
        alternatives.map(map),
    ).get("value");
}
/**
 * Earlier releases published requester answers that no snapshot names any more, so the
 * three-way merge keeps them. The Gateway lists them as `retired` (requester => name =>
 * address); a live answer that still holds that address goes, and a desired one stays
 * (docs/reference/private-dns.md#public-process-names).
 */
function withdrawRetired(
    merged: unknown,
    desired: unknown,
    retired: unknown,
): unknown {
    if (!object(merged) || !object(retired)) return merged;
    const overrides = merged.overrides;
    if (!object(overrides)) return merged;
    const wanted = object(desired) && object(desired.overrides)
        ? desired.overrides
        : {};
    const result: Record<string, unknown> = { ...overrides };
    for (const [key, names] of Object.entries(retired)) {
        const live = result[key];
        if (!object(names) || !object(live)) continue;
        const keep = object(wanted[key]) ? wanted[key] : {};
        const left: Record<string, unknown> = { ...live };
        for (const [name, address] of Object.entries(names)) {
            if (name in keep || left[name] !== address) continue;
            delete left[name];
        }
        // A map left empty answers nothing, even one the desired state names (a withdrawal's after state keeps the requester
        // with no answer): it goes, as the merge drops it and the Gateway's render omits it.
        if (Object.keys(left).length === 0) {
            delete result[key];
        } else result[key] = left;
    }
    return { ...merged, overrides: result };
}
/**
 * The catalog as the Gateway's canonical render (RouteFileGuards::catalogDigest): every object's keys in byte order, an empty array
 * as an empty map, compact, unescaped, and one newline, as orbit_route_withdraw.canonical_catalog writes it. The bytes no longer
 * depend on the order of the file merged into, so the engine's guard finds the admitted state; DNS answers are unchanged.
 */
export function canonicalCatalog(value: unknown): string {
    const encode = (item: unknown): string => {
        if (Array.isArray(item)) {
            return item.length === 0 ? "{}" : `[${item.map(encode).join(",")}]`;
        }
        if (object(item)) {
            const keys = Object.keys(item).sort((left, right) => left < right ? -1 : left > right ? 1 : 0);
            return `{${keys.map((key) => `${JSON.stringify(key)}:${encode(item[key])}`).join(",")}}`;
        }
        return JSON.stringify(item);
    };
    return encode(value) + "\n";
}

export function mergeDns(
    before: { records: string; catalog: string },
    after: { records: string; catalog: string; retired?: unknown },
    current: { records: string; catalog: string },
    alternatives: { records: string; catalog: string }[] = [],
) {
    const desired = JSON.parse(after.catalog);
    const values = mergeSections(
        records(before.records),
        records(after.records),
        records(current.records),
        "dns",
        alternatives.map((value) => records(value.records)),
    );
    return {
        records: "# Managed by Orbit.\n" +
            [...values.values()].sort().join("\n") + "\n",
        catalog: canonicalCatalog(
            withdrawRetired(
                catalog(
                    JSON.parse(before.catalog),
                    desired,
                    JSON.parse(current.catalog),
                    alternatives.map((value) => JSON.parse(value.catalog)),
                    true,
                ),
                desired,
                after.retired,
            ),
        ),
    };
}
