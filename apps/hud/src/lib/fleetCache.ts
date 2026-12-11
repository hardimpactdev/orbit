import { nodeSummary } from "@/lib/nodeHealth";
import type {
  GatewayStatus,
  OrbitActivity,
  OrbitInstance,
  OrbitNode,
  OrbitOperation,
  OrbitProcess,
  OrbitRoute,
} from "@/types";

export const FLEET_CACHE_DB_NAME = "orbit-hud-local-first";
export const FLEET_CACHE_DB_VERSION = 1;
export const FLEET_CACHE_STORE = "snapshots";
export const FLEET_CACHE_SCHEMA_VERSION = 1;

export interface CachedFleetPayload {
  status: GatewayStatus | null;
  nodes: OrbitNode[];
  instances: OrbitInstance[];
  processes: OrbitProcess[];
  routes: OrbitRoute[];
  operations: OrbitOperation[];
  activities: OrbitActivity[];
}

export interface CachedFleetRecord extends CachedFleetPayload {
  key: string;
  schemaVersion: number;
  savedAt: number;
}

export interface HydratedFleetResult {
  record: CachedFleetRecord;
  durationMs: number;
}

export interface FleetCacheStorage {
  get(key: string): Promise<CachedFleetRecord | null>;
  put(record: CachedFleetRecord): Promise<void>;
  delete(key: string): Promise<void>;
}

export function normalizeCacheKey(origin: string): string {
  return origin.trim().replace(/\/+$/, "").toLowerCase() || "default";
}

function isValidCachedRecord(value: unknown): value is CachedFleetRecord {
  if (!value || typeof value !== "object") return false;
  const rec = value as Partial<CachedFleetRecord>;
  return (
    typeof rec.key === "string" &&
    rec.schemaVersion === FLEET_CACHE_SCHEMA_VERSION &&
    typeof rec.savedAt === "number" &&
    Number.isFinite(rec.savedAt) &&
    Array.isArray(rec.nodes) &&
    Array.isArray(rec.instances) &&
    Array.isArray(rec.processes) &&
    Array.isArray(rec.routes) &&
    Array.isArray(rec.operations) &&
    Array.isArray(rec.activities)
  );
}

class IndexedDbFleetStorage implements FleetCacheStorage {
  private dbPromise: Promise<IDBDatabase | null> | null = null;

  private open(): Promise<IDBDatabase | null> {
    if (typeof indexedDB === "undefined") {
      return Promise.resolve(null);
    }
    if (this.dbPromise) {
      return this.dbPromise;
    }

    this.dbPromise = new Promise<IDBDatabase | null>((resolve) => {
      try {
        const req = indexedDB.open(FLEET_CACHE_DB_NAME, FLEET_CACHE_DB_VERSION);
        req.onupgradeneeded = () => {
          const db = req.result;
          if (!db.objectStoreNames.contains(FLEET_CACHE_STORE)) {
            db.createObjectStore(FLEET_CACHE_STORE, { keyPath: "key" });
          }
        };
        req.onsuccess = () => {
          const db = req.result;
          db.onversionchange = () => {
            db.close();
            this.dbPromise = null;
          };
          resolve(db);
        };
        req.onerror = () => {
          this.dbPromise = null;
          resolve(null);
        };
        req.onblocked = () => {
          this.dbPromise = null;
          resolve(null);
        };
      } catch {
        this.dbPromise = null;
        resolve(null);
      }
    });

    return this.dbPromise;
  }

  async get(key: string): Promise<CachedFleetRecord | null> {
    const db = await this.open();
    if (!db) return null;
    return new Promise<CachedFleetRecord | null>((resolve) => {
      try {
        const tx = db.transaction(FLEET_CACHE_STORE, "readonly");
        const store = tx.objectStore(FLEET_CACHE_STORE);
        const req = store.get(key);
        req.onsuccess = () => {
          resolve(isValidCachedRecord(req.result) ? req.result : null);
        };
        req.onerror = () => resolve(null);
      } catch {
        resolve(null);
      }
    });
  }

  async put(record: CachedFleetRecord): Promise<void> {
    const db = await this.open();
    if (!db) return;
    await new Promise<void>((resolve) => {
      try {
        const tx = db.transaction(FLEET_CACHE_STORE, "readwrite");
        tx.objectStore(FLEET_CACHE_STORE).put(record);
        tx.oncomplete = () => resolve();
        tx.onerror = () => resolve();
        tx.onabort = () => resolve();
      } catch {
        resolve();
      }
    });
  }

  async delete(key: string): Promise<void> {
    const db = await this.open();
    if (!db) return;
    await new Promise<void>((resolve) => {
      try {
        const tx = db.transaction(FLEET_CACHE_STORE, "readwrite");
        tx.objectStore(FLEET_CACHE_STORE).delete(key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => resolve();
        tx.onabort = () => resolve();
      } catch {
        resolve();
      }
    });
  }
}

export function createMemoryFleetStorage(): FleetCacheStorage {
  const map = new Map<string, CachedFleetRecord>();
  return {
    async get(key) {
      const found = map.get(key);
      return found ? structuredClone(found) : null;
    },
    async put(record) {
      map.set(record.key, structuredClone(record));
    },
    async delete(key) {
      map.delete(key);
    },
  };
}

let activeStorage: FleetCacheStorage = new IndexedDbFleetStorage();

export function setFleetCacheStorageForTest(storage: FleetCacheStorage | null): void {
  activeStorage = storage ?? new IndexedDbFleetStorage();
}

export async function loadCachedFleet(
  gatewayOrigin: string,
  storage: FleetCacheStorage = activeStorage,
): Promise<HydratedFleetResult | null> {
  const started = typeof performance !== "undefined" ? performance.now() : Date.now();
  const key = normalizeCacheKey(gatewayOrigin);
  const record = await storage.get(key);
  if (!record || !isValidCachedRecord(record)) {
    return null;
  }
  const ended = typeof performance !== "undefined" ? performance.now() : Date.now();
  return {
    record: { ...record, nodes: record.nodes.map(nodeSummary) },
    durationMs: Math.max(0, ended - started),
  };
}

export async function saveCachedFleet(
  gatewayOrigin: string,
  payload: CachedFleetPayload,
  savedAt = Date.now(),
  storage: FleetCacheStorage = activeStorage,
): Promise<void> {
  const record: CachedFleetRecord = {
    key: normalizeCacheKey(gatewayOrigin),
    schemaVersion: FLEET_CACHE_SCHEMA_VERSION,
    savedAt,
    status: payload.status,
    nodes: payload.nodes.map(nodeSummary),
    instances: payload.instances,
    processes: payload.processes,
    routes: payload.routes,
    operations: payload.operations,
    activities: payload.activities.slice(0, 200),
  };
  await storage.put(record);
}

export async function clearCachedFleet(
  gatewayOrigin: string,
  storage: FleetCacheStorage = activeStorage,
): Promise<void> {
  await storage.delete(normalizeCacheKey(gatewayOrigin));
}
