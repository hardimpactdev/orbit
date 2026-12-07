import type { SwCacheState } from "@/types";

export interface SwStatusUpdate {
  status: SwCacheState;
  buildId: string;
  servedFromCache: boolean;
  updateBuildId?: string | null;
}

let waitingWorker: ServiceWorker | null = null;
let currentRegistration: ServiceWorkerRegistration | null = null;
let reloadingForUpdate = false;

export function currentHudBuildId(): string {
  return typeof __ORBIT_HUD_BUILD__ === "string" ? __ORBIT_HUD_BUILD__ : "dev";
}

function detectServedFromSwCache(): boolean {
  if (typeof navigator === "undefined" || !("serviceWorker" in navigator)) return false;
  if (!navigator.serviceWorker.controller) return false;
  if (typeof performance === "undefined" || typeof performance.getEntriesByType !== "function") {
    return true;
  }
  const nav = performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming | undefined;
  if (!nav) return true;
  // When a Service Worker intercepts the navigation response from Cache Storage,
  // `workerStart > 0` and `transferSize === 0` (no bytes transferred over the network).
  return nav.workerStart > 0 && nav.transferSize === 0;
}

export function registerHudServiceWorker(
  onUpdate: (update: SwStatusUpdate) => void,
): () => void {
  const buildId = currentHudBuildId();

  if (import.meta.env.DEV) {
    onUpdate({ status: "dev", buildId, servedFromCache: false });
    return () => {};
  }

  if (typeof window === "undefined" || !("serviceWorker" in navigator)) {
    onUpdate({ status: "unsupported", buildId, servedFromCache: false });
    return () => {};
  }

  const servedFromCache = detectServedFromSwCache();
  onUpdate({
    status: navigator.serviceWorker.controller ? "cached" : "registering",
    buildId,
    servedFromCache,
  });

  const handleMessage = (event: MessageEvent) => {
    const data = event.data as { type?: string; buildId?: string } | null;
    if (!data || typeof data !== "object") return;
    if (data.type === "sw:update-ready") {
      onUpdate({
        status: "update-ready",
        buildId,
        servedFromCache,
        updateBuildId: data.buildId ?? null,
      });
    } else if (data.type === "sw:cached") {
      onUpdate({ status: "cached", buildId, servedFromCache });
    }
  };

  const handleControllerChange = () => {
    if (reloadingForUpdate) {
      window.location.reload();
    } else {
      onUpdate({ status: "cached", buildId, servedFromCache: detectServedFromSwCache() });
    }
  };

  navigator.serviceWorker.addEventListener("message", handleMessage);
  navigator.serviceWorker.addEventListener("controllerchange", handleControllerChange);

  const trackInstalling = (worker: ServiceWorker) => {
    worker.addEventListener("statechange", () => {
      if (worker.state === "installed") {
        if (navigator.serviceWorker.controller) {
          waitingWorker = worker;
          onUpdate({ status: "update-ready", buildId, servedFromCache });
        } else {
          onUpdate({ status: "cached", buildId, servedFromCache });
        }
      }
    });
  };

  void navigator.serviceWorker
    .register("./sw.js", { scope: "./", updateViaCache: "none" })
    .then((registration) => {
      currentRegistration = registration;

      if (registration.waiting) {
        waitingWorker = registration.waiting;
        onUpdate({ status: "update-ready", buildId, servedFromCache });
      } else if (registration.active) {
        onUpdate({ status: "cached", buildId, servedFromCache });
      }

      if (registration.installing) {
        trackInstalling(registration.installing);
      }

      registration.addEventListener("updatefound", () => {
        if (registration.installing) {
          trackInstalling(registration.installing);
        }
      });
    })
    .catch(() => {
      onUpdate({ status: "error", buildId, servedFromCache: false });
    });

  const checkForUpdate = () => {
    if (document.visibilityState === "visible") {
      void currentRegistration?.update().catch(() => {});
    }
  };

  document.addEventListener("visibilitychange", checkForUpdate);
  const updatePoll = window.setInterval(() => {
    if (!document.hidden) {
      void currentRegistration?.update().catch(() => {});
    }
  }, 60_000);

  return () => {
    window.clearInterval(updatePoll);
    document.removeEventListener("visibilitychange", checkForUpdate);
    navigator.serviceWorker.removeEventListener("message", handleMessage);
    navigator.serviceWorker.removeEventListener("controllerchange", handleControllerChange);
  };
}

export function applySwUpdate(): void {
  const target = waitingWorker ?? currentRegistration?.waiting ?? null;
  if (target) {
    reloadingForUpdate = true;
    target.postMessage({ type: "sw:skip-waiting" });
    return;
  }
  if (typeof window !== "undefined") {
    window.location.reload();
  }
}

export async function checkSwUpdateNow(): Promise<void> {
  await currentRegistration?.update().catch(() => {});
}

export async function purgeServiceWorkerCaches(): Promise<void> {
  if (typeof caches !== "undefined") {
    const keys = await caches.keys();
    await Promise.all(keys.map((k) => caches.delete(k)));
  }
  if (typeof navigator !== "undefined" && "serviceWorker" in navigator) {
    const regs = await navigator.serviceWorker.getRegistrations();
    await Promise.all(regs.map((r) => r.unregister()));
  }
}
