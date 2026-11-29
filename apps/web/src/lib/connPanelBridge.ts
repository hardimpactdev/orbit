import { useSyncExternalStore } from "react";

export type ConnPanelAppearance = "light" | "dark";

export interface ConnPanelThemePayload {
    appearance?: ConnPanelAppearance;
    vars?: Record<string, string>;
}

export interface ConnPanelContext {
    ownerKey?: string | null;
    threadId?: string | null;
    projectId?: string | null;
    workspaceRoot?: string | null;
}

export type ConnPanelToolResult = { navigated: true; path: string } | { error: string };

export interface ConnPanelBridge {
    setTheme: (payload: ConnPanelThemePayload) => void;
    setContext: (context: ConnPanelContext | null) => void;
    handleToolCall: (tool: string, args?: Record<string, unknown>) => Promise<ConnPanelToolResult>;
}

export interface ConnPanelRouter {
    navigate: (options: { href: string }) => Promise<unknown> | unknown;
}

type PendingEntry =
    | ((bridge: ConnPanelBridge) => void)
    | [string, ...unknown[]]
    | {
          method?: string;
          type?: string;
          args?: unknown[];
          payload?: unknown;
          data?: unknown;
          theme?: ConnPanelThemePayload;
          context?: ConnPanelContext | null;
          tool?: string;
      };

type PendingQueue =
    | PendingEntry[]
    | {
          theme?: ConnPanelThemePayload;
          context?: ConnPanelContext | null;
      };

declare global {
    interface Window {
        __connPanel?: ConnPanelBridge;
        __connPanelPending?: PendingQueue;
    }
}

export const CONN_PANEL_CONTEXT_EVENT = "conn-panel:context";

let currentContext: ConnPanelContext | null = null;
const contextListeners = new Set<() => void>();

export function getConnPanelContext(): ConnPanelContext | null {
    return currentContext;
}

export function subscribeConnPanelContext(listener: () => void): () => void {
    contextListeners.add(listener);

    return () => {
        contextListeners.delete(listener);
    };
}

export function useConnPanelContext(): ConnPanelContext | null {
    return useSyncExternalStore(subscribeConnPanelContext, getConnPanelContext, () => null);
}

export function resetConnPanelContext(): void {
    currentContext = null;
    contextListeners.forEach((listener) => listener());
}

/**
 * Accepts only in-app paths starting with a single `/` and rejects external or protocol-relative URLs.
 */
export function validateOrbitNavigatePath(path: unknown): string | null {
    if (typeof path !== "string") {
        return null;
    }

    const trimmed = path.trim();

    if (
        trimmed === "" ||
        !trimmed.startsWith("/") ||
        trimmed.startsWith("//") ||
        trimmed.startsWith("/\\")
    ) {
        return null;
    }

    return trimmed;
}

function normalizeCssVarName(name: string): string | null {
    const trimmed = name.trim();

    if (trimmed === "") {
        return null;
    }

    return trimmed.startsWith("--") ? trimmed : `--${trimmed}`;
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
    return typeof value === "object" && value !== null && !Array.isArray(value);
}

function replayPendingEntry(bridge: ConnPanelBridge, entry: unknown): void {
    if (typeof entry === "function") {
        (entry as (bridge: ConnPanelBridge) => void)(bridge);

        return;
    }

    if (Array.isArray(entry)) {
        const [method, ...rest] = entry;

        if (method === "setTheme" && isObjectRecord(rest[0])) {
            bridge.setTheme(rest[0] as ConnPanelThemePayload);
        } else if (method === "setContext" && (rest[0] === null || isObjectRecord(rest[0]))) {
            bridge.setContext(rest[0] as ConnPanelContext | null);
        } else if (method === "handleToolCall" && typeof rest[0] === "string") {
            void bridge.handleToolCall(rest[0], isObjectRecord(rest[1]) ? rest[1] : undefined);
        }

        return;
    }

    if (!isObjectRecord(entry)) {
        return;
    }

    const method = typeof entry.method === "string" ? entry.method : undefined;
    const type = typeof entry.type === "string" ? entry.type : undefined;
    const args = Array.isArray(entry.args) ? entry.args : undefined;

    if (method === "setTheme" || type === "setTheme" || type === "theme") {
        const payload = args?.[0] ?? entry.theme ?? entry.payload ?? entry.data;

        if (isObjectRecord(payload)) {
            bridge.setTheme(payload as ConnPanelThemePayload);
        }

        return;
    }

    if (method === "setContext" || type === "setContext" || type === "context") {
        const payload = args?.[0] ?? entry.context ?? entry.payload ?? entry.data;

        if (payload === null || isObjectRecord(payload)) {
            bridge.setContext(payload as ConnPanelContext | null);
        }

        return;
    }

    if (method === "handleToolCall" || type === "handleToolCall" || type === "toolCall") {
        const tool = typeof args?.[0] === "string" ? args[0] : entry.tool;
        const toolArgs = args?.[1] ?? entry.payload ?? entry.data;

        if (typeof tool === "string") {
            void bridge.handleToolCall(tool, isObjectRecord(toolArgs) ? toolArgs : undefined);
        }
    }
}

export interface InstallConnPanelBridgeOptions {
    router: ConnPanelRouter;
    window?: Window;
    document?: Document;
}

/**
 * Registers `window.__connPanel` so Conn can theme, contextualize, and drive `@orbit/web`
 * as a chromeless panel while leaving standalone usage completely untouched.
 */
export function installConnPanelBridge(options: InstallConnPanelBridgeOptions): () => void {
    const win = options.window ?? globalThis.window;
    const doc = options.document ?? win?.document ?? globalThis.document;
    const appliedVars = new Set<string>();

    const bridge: ConnPanelBridge = {
        setTheme(payload: ConnPanelThemePayload): void {
            const root = doc?.documentElement;

            if (!root) {
                return;
            }

            root.setAttribute("data-conn-panel", "true");

            if (payload.appearance === "light" || payload.appearance === "dark") {
                root.setAttribute("data-theme", payload.appearance);
                root.style.colorScheme = payload.appearance;
                root.classList.toggle("light", payload.appearance === "light");
                root.classList.toggle("dark", payload.appearance === "dark");
            }

            const nextVars = new Set<string>();

            if (payload.vars) {
                for (const [rawKey, value] of Object.entries(payload.vars)) {
                    if (typeof value !== "string" || value.trim() === "") {
                        continue;
                    }

                    const key = normalizeCssVarName(rawKey);

                    if (key === null) {
                        continue;
                    }

                    root.style.setProperty(key, value);
                    nextVars.add(key);
                }
            }

            for (const previousKey of appliedVars) {
                if (!nextVars.has(previousKey)) {
                    root.style.removeProperty(previousKey);
                }
            }

            appliedVars.clear();
            nextVars.forEach((key) => appliedVars.add(key));
        },

        setContext(context: ConnPanelContext | null): void {
            currentContext =
                context === null
                    ? null
                    : {
                          ownerKey: context.ownerKey ?? null,
                          threadId: context.threadId ?? null,
                          projectId: context.projectId ?? null,
                          workspaceRoot: context.workspaceRoot ?? null,
                      };

            contextListeners.forEach((listener) => listener());

            if (
                win &&
                typeof win.dispatchEvent === "function" &&
                typeof CustomEvent === "function"
            ) {
                win.dispatchEvent(
                    new CustomEvent<ConnPanelContext | null>(CONN_PANEL_CONTEXT_EVENT, {
                        detail: currentContext,
                    }),
                );
            }
        },

        async handleToolCall(
            tool: string,
            args?: Record<string, unknown>,
        ): Promise<ConnPanelToolResult> {
            if (tool !== "orbit_navigate") {
                return { error: `Unknown tool: ${tool}` };
            }

            const path = validateOrbitNavigatePath(args?.path);

            if (path === null) {
                return { error: "Invalid path: path must start with /" };
            }

            await options.router.navigate({ href: path });

            return { navigated: true, path };
        },
    };

    if (win) {
        win.__connPanel = bridge;

        const pending = win.__connPanelPending;
        delete win.__connPanelPending;

        if (Array.isArray(pending)) {
            for (const entry of pending) {
                replayPendingEntry(bridge, entry);
            }
        } else if (isObjectRecord(pending)) {
            if (isObjectRecord(pending.theme)) {
                bridge.setTheme(pending.theme as ConnPanelThemePayload);
            }

            if (pending.context === null || isObjectRecord(pending.context)) {
                bridge.setContext(pending.context as ConnPanelContext | null);
            }
        }
    }

    return () => {
        if (win && win.__connPanel === bridge) {
            delete win.__connPanel;
        }
    };
}
