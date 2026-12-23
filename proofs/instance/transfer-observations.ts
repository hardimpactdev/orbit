import { get } from "../lib/api";
import { transferApps } from "../lib/apps";
import type { World } from "../lib/incus";
import { guestFacts } from "../lib/transfer";
import { records, type Snapshot } from "./transfer-evidence";

export function readRecords(w: World, id: number, prod: boolean) {
  const base = "/instances/" + id;
  return records(
    get(w, base),
    get(w, "/routes?instance=" + id),
    prod ? get(w, base + "/releases") : null,
  );
}

export function snapshot(w: World, id: number, prod: boolean): Snapshot {
  const api = readRecords(w, id, prod);
  const guests = transferApps.map((node) => guestFacts(w, node, prod, id, api.container));
  return { api, guests };
}
