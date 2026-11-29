import { afterEach, describe, expect, it, vi } from "vite-plus/test";
import {
    CONN_PANEL_CONTEXT_EVENT,
    getConnPanelContext,
    installConnPanelBridge,
    resetConnPanelContext,
    subscribeConnPanelContext,
    validateOrbitNavigatePath,
    type ConnPanelContext,
} from "./connPanelBridge";

function createFakeDom() {
    const attributes = new Map<string, string>();
    const classes = new Set<string>();
    const styles = new Map<string, string>();
    let colorScheme = "";

    const documentElement = {
        setAttribute: (name: string, value: string) => {
            attributes.set(name, value);
        },
        getAttribute: (name: string) => attributes.get(name) ?? null,
        hasAttribute: (name: string) => attributes.has(name),
        classList: {
            toggle: (token: string, force?: boolean) => {
                if (force === undefined) {
                    if (classes.has(token)) {
                        classes.delete(token);

                        return false;
                    }
                    classes.add(token);

                    return true;
                }
                if (force) {
                    classes.add(token);

                    return true;
                }
                classes.delete(token);

                return false;
            },
            contains: (token: string) => classes.has(token),
        },
        style: {
            get colorScheme() {
                return colorScheme;
            },
            set colorScheme(value: string) {
                colorScheme = value;
            },
            setProperty: (name: string, value: string) => {
                styles.set(name, value);
            },
            getPropertyValue: (name: string) => styles.get(name) ?? "",
            removeProperty: (name: string) => {
                const previous = styles.get(name) ?? "";
                styles.delete(name);

                return previous;
            },
        },
    };

    const win = Object.assign(new EventTarget(), {
        document: { documentElement },
    });

    return {
        win: win as unknown as Window,
        doc: { documentElement } as unknown as Document,
        attributes,
        classes,
        styles,
        getColorScheme: () => colorScheme,
    };
}

afterEach(() => {
    resetConnPanelContext();
});

describe("validateOrbitNavigatePath", () => {
    it("accepts in-app paths starting with a single slash", () => {
        expect(validateOrbitNavigatePath("/")).toBe("/");
        expect(validateOrbitNavigatePath("/nodes")).toBe("/nodes");
        expect(validateOrbitNavigatePath("/instances?node=1")).toBe("/instances?node=1");
        expect(validateOrbitNavigatePath("  /tasks/42  ")).toBe("/tasks/42");
    });

    it("rejects external, protocol-relative, relative, and non-string paths", () => {
        expect(validateOrbitNavigatePath("https://example.com/nodes")).toBeNull();
        expect(validateOrbitNavigatePath("http://example.com")).toBeNull();
        expect(validateOrbitNavigatePath("//evil.example/path")).toBeNull();
        expect(validateOrbitNavigatePath("/\\evil.example")).toBeNull();
        expect(validateOrbitNavigatePath("nodes")).toBeNull();
        expect(validateOrbitNavigatePath("")).toBeNull();
        expect(validateOrbitNavigatePath("   ")).toBeNull();
        expect(validateOrbitNavigatePath(null)).toBeNull();
        expect(validateOrbitNavigatePath(123)).toBeNull();
    });
});

describe("installConnPanelBridge", () => {
    it("leaves standalone DOM and context untouched until Conn calls the bridge", () => {
        const dom = createFakeDom();
        const navigate = vi.fn();
        const dispose = installConnPanelBridge({
            router: { navigate },
            window: dom.win,
            document: dom.doc,
        });

        expect(dom.win.__connPanel).toBeDefined();
        expect(dom.attributes.has("data-conn-panel")).toBe(false);
        expect(dom.attributes.has("data-theme")).toBe(false);
        expect(getConnPanelContext()).toBeNull();

        dispose();
        expect(dom.win.__connPanel).toBeUndefined();
    });

    it("applies Conn semantic CSS vars, appearance, and embedded marker via setTheme", () => {
        const dom = createFakeDom();
        const dispose = installConnPanelBridge({
            router: { navigate: vi.fn() },
            window: dom.win,
            document: dom.doc,
        });

        dom.win.__connPanel?.setTheme({
            appearance: "light",
            vars: {
                "--background": "#ffffff",
                "--foreground": "#111827",
                "--border": "#e5e7eb",
                accent: "#2563eb",
            },
        });

        expect(dom.attributes.get("data-conn-panel")).toBe("true");
        expect(dom.attributes.get("data-theme")).toBe("light");
        expect(dom.classes.has("light")).toBe(true);
        expect(dom.classes.has("dark")).toBe(false);
        expect(dom.getColorScheme()).toBe("light");
        expect(dom.styles.get("--background")).toBe("#ffffff");
        expect(dom.styles.get("--foreground")).toBe("#111827");
        expect(dom.styles.get("--border")).toBe("#e5e7eb");
        expect(dom.styles.get("--accent")).toBe("#2563eb");

        // Switching themes removes previously set vars that are omitted in the next payload.
        dom.win.__connPanel?.setTheme({
            appearance: "dark",
            vars: {
                "--background": "#0b1220",
                "--foreground": "#f8fafc",
            },
        });

        expect(dom.attributes.get("data-theme")).toBe("dark");
        expect(dom.classes.has("dark")).toBe(true);
        expect(dom.classes.has("light")).toBe(false);
        expect(dom.getColorScheme()).toBe("dark");
        expect(dom.styles.get("--background")).toBe("#0b1220");
        expect(dom.styles.get("--foreground")).toBe("#f8fafc");
        expect(dom.styles.has("--border")).toBe(false);
        expect(dom.styles.has("--accent")).toBe(false);

        dispose();
    });

    it("stores Conn context in the reactive store and emits a window event", () => {
        const dom = createFakeDom();
        const dispose = installConnPanelBridge({
            router: { navigate: vi.fn() },
            window: dom.win,
            document: dom.doc,
        });

        const listener = vi.fn();
        const unsubscribe = subscribeConnPanelContext(listener);
        const events: Array<ConnPanelContext | null> = [];
        dom.win.addEventListener(CONN_PANEL_CONTEXT_EVENT, (event) => {
            events.push((event as CustomEvent<ConnPanelContext | null>).detail);
        });

        dom.win.__connPanel?.setContext({
            ownerKey: "env-beast:proj-1",
            threadId: "thread-42",
            projectId: "proj-1",
            workspaceRoot: "/Users/nckrtl/apps/orbit",
        });

        expect(getConnPanelContext()).toEqual({
            ownerKey: "env-beast:proj-1",
            threadId: "thread-42",
            projectId: "proj-1",
            workspaceRoot: "/Users/nckrtl/apps/orbit",
        });
        expect(listener).toHaveBeenCalledOnce();
        expect(events).toEqual([
            {
                ownerKey: "env-beast:proj-1",
                threadId: "thread-42",
                projectId: "proj-1",
                workspaceRoot: "/Users/nckrtl/apps/orbit",
            },
        ]);

        unsubscribe();
        dispose();
    });

    it("navigates TanStack Router on orbit_navigate and rejects invalid paths or unknown tools", async () => {
        const dom = createFakeDom();
        const navigate = vi.fn(async () => {});
        const dispose = installConnPanelBridge({
            router: { navigate },
            window: dom.win,
            document: dom.doc,
        });

        await expect(
            dom.win.__connPanel?.handleToolCall("orbit_navigate", { path: "/nodes" }),
        ).resolves.toEqual({
            navigated: true,
            path: "/nodes",
        });
        expect(navigate).toHaveBeenCalledExactlyOnceWith({ href: "/nodes" });

        navigate.mockClear();

        await expect(
            dom.win.__connPanel?.handleToolCall("orbit_navigate", {
                path: "https://evil.example/phish",
            }),
        ).resolves.toEqual({
            error: "Invalid path: path must start with /",
        });
        await expect(
            dom.win.__connPanel?.handleToolCall("orbit_navigate", { path: "//evil.example" }),
        ).resolves.toEqual({
            error: "Invalid path: path must start with /",
        });
        await expect(
            dom.win.__connPanel?.handleToolCall("orbit_navigate", { path: "nodes" }),
        ).resolves.toEqual({
            error: "Invalid path: path must start with /",
        });
        expect(navigate).not.toHaveBeenCalled();

        await expect(
            dom.win.__connPanel?.handleToolCall("unknown_tool", { path: "/" }),
        ).resolves.toEqual({
            error: "Unknown tool: unknown_tool",
        });

        dispose();
    });

    it("drains queued window.__connPanelPending calls on boot", async () => {
        const dom = createFakeDom();
        const navigate = vi.fn(async () => {});

        dom.win.__connPanelPending = [
            {
                method: "setTheme",
                args: [{ appearance: "dark", vars: { "--background": "#101216" } }],
            },
            {
                type: "context",
                payload: {
                    ownerKey: "env-mini:proj-2",
                    threadId: "thread-9",
                    projectId: "proj-2",
                    workspaceRoot: "/srv/orbit",
                },
            },
            ["handleToolCall", "orbit_navigate", { path: "/tasks" }],
        ];

        const dispose = installConnPanelBridge({
            router: { navigate },
            window: dom.win,
            document: dom.doc,
        });

        expect(dom.win.__connPanelPending).toBeUndefined();
        expect(dom.attributes.get("data-conn-panel")).toBe("true");
        expect(dom.styles.get("--background")).toBe("#101216");
        expect(getConnPanelContext()).toEqual({
            ownerKey: "env-mini:proj-2",
            threadId: "thread-9",
            projectId: "proj-2",
            workspaceRoot: "/srv/orbit",
        });
        expect(navigate).toHaveBeenCalledExactlyOnceWith({ href: "/tasks" });

        dispose();
    });
});
