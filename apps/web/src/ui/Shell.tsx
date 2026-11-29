import { useQuery } from "@tanstack/react-query";
import { Outlet, useLocation } from "@tanstack/react-router";
import { useEffect, useLayoutEffect, useState, useSyncExternalStore } from "react";
import { transportLabel } from "../api/client";
import { extensionsQuery } from "../api/extensions";
import { queryClient } from "../api/queryClient";
import { useFleet } from "../api/queries";
import { taskGroupsQuery } from "../api/tasks";
import { counts } from "../fleet/fleet";
import { connectRealtime } from "../realtime/connect";
import { resetPollBackoff, useLiveness, usePollingReason } from "../realtime/liveness";
import { useTaskPoll } from "../realtime/polling";
import { Frame } from "./Frame";
import {
    FILTERED_SECTIONS,
    extensionSectionVisible,
    navFor,
    useNav,
    SECTION_TITLES,
    SECTIONS,
    type Section,
    useGo,
} from "./go";
import { useKeyboard } from "./keyboard";
import { MenuPopup } from "./MenuPopup";
import { Modal } from "./Modal";
import { pageTarget } from "./page";
import { PageHeaderSlot } from "./PageHeader";
import { ui, useUi } from "./store";
import { ViewportReadout } from "./viewportReadout";

declare const __ORBIT_GATEWAY__: string | null;

/** `data-testid` for each main-nav entry. The feature map lists these ids. */
const NAV_TEST_ID = {
    dashboard: "nav-dashboard",
    nodes: "nav-nodes",
    projects: "nav-projects",
    instances: "nav-instances",
    processes: "nav-processes",
    schedules: "nav-schedules",
    databases: "nav-databases",
    firewall: "nav-firewall",
    quota: "nav-quota",
    tasks: "nav-tasks",
    activity: "nav-activity",
} as const satisfies Record<Section, string>;

const desktopQuery = "(min-width: 768px)";
const desktop = () => window.matchMedia(desktopQuery).matches;
const subscribeDesktop = (notify: () => void) => {
    const media = window.matchMedia(desktopQuery);
    media.addEventListener("change", notify);

    return () => media.removeEventListener("change", notify);
};

/** The width where the main nav collapses into the header menu. Same breakpoint as `md`. */
function useDesktop(): boolean {
    return useSyncExternalStore(subscribeDesktop, desktop, () => false);
}

/**
 * The mapped id belongs to one nav. The desktop copy stays mounted under `hidden md:block` while the
 * phone menu is open, and a strict locator rejects two matches even when one is hidden.
 */
function mappedNavTestId(key: Section, active: boolean): string | undefined {
    return active ? NAV_TEST_ID[key] : undefined;
}

function homeScreenLaunch(): boolean {
    const standalone = (navigator as Navigator & { standalone?: boolean }).standalone;

    return window.matchMedia("(display-mode: standalone)").matches || standalone === true;
}

function navCount(
    key: Section,
    totals: ReturnType<typeof counts>,
    taskCount: number | null,
): [number | null, number] {
    if (key === "dashboard" || key === "quota" || key === "activity") {
        return [null, 0];
    }

    if (key === "tasks") {
        return [taskCount, 0];
    }

    return totals[key];
}

function Navigation({
    section,
    id,
    headerRef,
    actionsRef,
    mapped,
}: {
    section: Section;
    id: string | undefined;
    headerRef: (element: HTMLDivElement | null) => void;
    actionsRef: (element: HTMLDivElement | null) => void;
    /** False on a phone, where this nav is only the hidden desktop copy. */
    mapped: boolean;
}) {
    const go = useGo();
    const fleet = useFleet();
    const nav = useNav();
    const hovered = useUi((state) => state.hover === "nav" && state.focus === null);
    const totals = counts(fleet);
    const tasksEnabled = nav.includes("tasks");
    const taskGroups = useQuery({
        ...taskGroupsQuery,
        enabled: tasksEnabled,
        refetchInterval: useTaskPoll(),
    });
    const taskCount = tasksEnabled ? (taskGroups.data?.length ?? null) : null;
    const active = navFor(section, id, fleet);

    return (
        <Frame
            title="Nav"
            className="w-full"
            onMouseDown={() => ui.set({ hover: "nav", focus: null })}
        >
            <div className="flex items-stretch gap-x-[2ch]">
                <div className="flex min-w-0 flex-1 flex-wrap gap-x-[2ch] gap-y-[4px]">
                    {nav.map((key) => {
                        const [count, warn] = navCount(key, totals, taskCount);

                        return (
                            <div
                                key={key}
                                className="row nav-row"
                                data-link=""
                                data-testid={mappedNavTestId(key, mapped)}
                                style={{ gridTemplateColumns: "auto auto", columnGap: "1ch" }}
                                data-selected={key === active ? "" : undefined}
                                data-focused={hovered ? "" : undefined}
                                onClick={() => go.section(key)}
                            >
                                <span>{SECTION_TITLES[key]}</span>
                                <span
                                    className={`text-right ${warn > 0 && !(key === active && hovered) ? "text-yellow" : ""}`}
                                >
                                    {count ?? ""}
                                </span>
                            </div>
                        );
                    })}
                </div>
                <div
                    ref={actionsRef}
                    className="navigation-actions ml-auto flex shrink-0 items-center empty:hidden"
                />
            </div>
            <div ref={headerRef} />
        </Frame>
    );
}

function footerHint(section: Section, onList: boolean, onForm: boolean, navCount: number): string {
    const { menu, focus } = ui.get();

    if (menu !== null) {
        return menu.confirm
            ? "↑↓ choose · Enter or click confirms · Esc cancels"
            : "↑↓ choose · Enter or click runs · Esc closes";
    }

    if (onForm) {
        return "Tab moves between fields · Space toggles a role · Enter creates the node · Esc cancels";
    }

    if (focus !== null) {
        return "↑↓ move · Enter or click opens · x or right-click actions · Esc back to panes";
    }

    if (section === "tasks") {
        return "Tab moves between links · Enter opens · Esc back";
    }

    if (section === "activity" && onList) {
        return `↑↓ the log · Enter opens a row · 1-${navCount} jump`;
    }

    if (!onList) {
        return "←→ navigation or page · ↑↓ panes · Enter focuses · Esc back · x or right-click actions";
    }

    return `↑↓ sections · → into the page · 1-${navCount} jump${section === "nodes" ? " · c or + create" : ""}${FILTERED_SECTIONS.includes(section) ? " · n/p filters" : ""}`;
}

/** Full-width navigation above the open page, with key hints and WebSocket status in the footer. */
export function Shell() {
    const [headerSlot, setHeaderSlot] = useState<HTMLDivElement | null>(null);
    const [actionsSlot, setActionsSlot] = useState<HTMLDivElement | null>(null);
    const liveness = useLiveness();
    const pollingReason = usePollingReason();
    const nav = useNav();
    const extensions = useQuery(extensionsQuery).data;
    const { pathname } = useLocation();
    const [first, second] = pathname.split("/").filter(Boolean);
    const section = (SECTIONS as readonly string[]).includes(first ?? "")
        ? (first as Section)
        : "dashboard";
    const message = useUi((state) => state.message);
    const [mobileMenuOpen, setMobileMenuOpen] = useState(false);
    const onDesktop = useDesktop();
    const go = useGo();
    const fleet = useFleet();
    const totals = counts(fleet);
    const tasksEnabled = extensions?.tasks === true;
    const taskGroups = useQuery({
        ...taskGroupsQuery,
        enabled: tasksEnabled,
        refetchInterval: useTaskPoll(),
    });
    const taskCount = tasksEnabled ? (taskGroups.data?.length ?? null) : null;
    const activeNav = navFor(section, second, fleet);

    useUi((state) => `${state.focus}|${state.menu === null}|${state.menu?.confirm}`);
    useKeyboard(pageTarget);

    useEffect(() => {
        setMobileMenuOpen(false);
    }, [pathname]);

    useLayoutEffect(() => {
        const media = window.matchMedia("(display-mode: standalone)");
        const sync = () => {
            document.documentElement.toggleAttribute("data-standalone", homeScreenLaunch());
        };
        sync();
        media.addEventListener("change", sync);

        return () => {
            media.removeEventListener("change", sync);
            document.documentElement.removeAttribute("data-standalone");
        };
    }, []);

    useEffect(() => {
        const controller = new AbortController();
        void connectRealtime(queryClient, controller.signal);

        return () => controller.abort();
    }, []);

    const gateway =
        transportLabel() ??
        (__ORBIT_GATEWAY__ ?? window.location.origin).replace(/^https?:\/\//, "");
    // A green dot means the WebSocket is subscribed. Anything else says why in its tooltip; the lists poll meanwhile, less and less often.
    const status =
        liveness === "live"
            ? "Live: connected to the Gateway's WebSocket."
            : `${
                  liveness === "reconnecting"
                      ? "Reconnecting to the Gateway's WebSocket"
                      : `Not connected to the WebSocket${pollingReason === null ? "" : ` (${pollingReason})`}`
              }. Lists refresh every 30 seconds, then less often, up to every 5 minutes, and not while the tab is hidden.`;

    return (
        <PageHeaderSlot.Provider value={{ header: headerSlot, actions: actionsSlot }}>
            <div data-app-shell="" className="app-shell box-border min-w-0 max-w-full">
                <div
                    data-shell-layout=""
                    className="relative grid h-full min-w-0 max-w-full overflow-x-hidden grid-cols-[minmax(0,1fr)] grid-rows-[auto_minmax(0,1fr)] md:grid-rows-[minmax(0,1fr)_auto] gap-y-[10px] px-[1ch] pt-[10px] md:pt-[14px] md:pb-[4px]"
                >
                    {/* Mobile Header Bar */}
                    <header className="flex items-center justify-between gap-2 px-[0.5ch] py-[2px] md:hidden">
                        <button
                            type="button"
                            data-testid="nav-menu"
                            className="cursor-pointer border border-line px-[1.5ch] py-[2px] font-bold text-fg hover:border-fg active:bg-fg active:text-bg"
                            onClick={() => setMobileMenuOpen((open) => !open)}
                            aria-label="Toggle navigation menu"
                        >
                            [ ☰ Menu ]
                        </button>
                        <span className="font-bold tracking-wider uppercase text-cyan">
                            {SECTION_TITLES[section] ?? "Orbit"}
                        </span>
                        <span className="flex items-center gap-[1ch] text-xs text-dim">
                            <span
                                role="status"
                                aria-label={status}
                                title={status}
                                className={`inline-block size-[8px] rounded-full ${
                                    liveness === "live"
                                        ? "bg-green"
                                        : liveness === "reconnecting"
                                          ? "animate-pulse bg-yellow"
                                          : "border border-dim"
                                }`}
                            />
                            <span className="max-w-[100px] truncate">{gateway}</span>
                        </span>
                    </header>

                    {/* Mobile navigation. Absolute so it stays inside the shell's one safe-area pad. */}
                    {mobileMenuOpen && (
                        <div
                            data-mobile-menu=""
                            className="absolute inset-0 z-50 flex flex-col bg-bg/95 p-[2ch] backdrop-blur-xs md:hidden"
                            onClick={(e) => {
                                if (e.target === e.currentTarget) setMobileMenuOpen(false);
                            }}
                        >
                            <Frame
                                title="Nav"
                                topRight={
                                    <button
                                        type="button"
                                        data-testid="nav-close"
                                        className="cursor-pointer text-dim hover:text-fg"
                                        onClick={() => setMobileMenuOpen(false)}
                                    >
                                        [× close]
                                    </button>
                                }
                                className="max-h-[90vh] w-full"
                            >
                                <div className="flex flex-col gap-y-[4px]">
                                    <div className="pb-[4px] text-xs font-bold tracking-wider text-dim uppercase">
                                        Main
                                    </div>
                                    {nav.map((key) => {
                                        const [count, warn] = navCount(key, totals, taskCount);
                                        const isSelected = key === activeNav;

                                        return (
                                            <div
                                                key={key}
                                                className="row"
                                                data-link=""
                                                data-testid={mappedNavTestId(key, !onDesktop)}
                                                data-selected={isSelected ? "" : undefined}
                                                onClick={() => {
                                                    go.section(key);
                                                    setMobileMenuOpen(false);
                                                }}
                                                style={{
                                                    gridTemplateColumns: "minmax(0, 1fr) 4ch",
                                                }}
                                            >
                                                <span
                                                    className={
                                                        isSelected ? "font-bold text-cyan" : ""
                                                    }
                                                >
                                                    {SECTION_TITLES[key]}
                                                </span>
                                                <span
                                                    className={`text-right ${warn > 0 ? "text-yellow" : "text-dim"}`}
                                                >
                                                    {count ?? ""}
                                                </span>
                                            </div>
                                        );
                                    })}

                                    <div className="mt-[12px] border-t border-line pt-[8px] pb-[4px] text-xs font-bold tracking-wider text-dim uppercase">
                                        Other Sections
                                    </div>
                                    {SECTIONS.filter(
                                        (sec) =>
                                            extensionSectionVisible(sec, extensions) &&
                                            !nav.includes(sec),
                                    ).map((sec) => {
                                        const isSelected = sec === section;

                                        return (
                                            <div
                                                key={sec}
                                                className="row"
                                                data-link=""
                                                data-testid={mappedNavTestId(sec, !onDesktop)}
                                                data-selected={isSelected ? "" : undefined}
                                                onClick={() => {
                                                    go.section(sec);
                                                    setMobileMenuOpen(false);
                                                }}
                                            >
                                                <span
                                                    className={
                                                        isSelected ? "font-bold text-cyan" : ""
                                                    }
                                                >
                                                    {SECTION_TITLES[sec] ?? sec}
                                                </span>
                                            </div>
                                        );
                                    })}
                                </div>
                                <ViewportReadout />
                            </Frame>
                        </div>
                    )}

                    <div className="grid min-h-0 min-w-0 max-w-full grid-cols-[minmax(0,1fr)] md:grid-rows-[auto_minmax(0,1fr)] md:gap-y-[var(--panel-gap)]">
                        <div className="hidden md:block">
                            <Navigation
                                section={section}
                                id={second}
                                headerRef={setHeaderSlot}
                                actionsRef={setActionsSlot}
                                mapped={onDesktop}
                            />
                        </div>
                        <main className="page-content min-h-0 min-w-0 flex-1 overflow-y-auto pb-[var(--shell-safe-bottom)] md:pb-0">
                            <Outlet />
                        </main>
                    </div>
                    {(onDesktop || message !== "" || liveness !== "live") && (
                        <footer
                            data-shell-footer=""
                            className="flex gap-[2ch] whitespace-nowrap px-[1ch] pb-[calc(var(--shell-safe-bottom)+4px)] text-dim md:pb-0"
                        >
                            <span className="min-w-0 flex-1 overflow-hidden text-ellipsis">
                                <span className="hidden md:inline">
                                    {footerHint(
                                        section,
                                        second === undefined,
                                        pathname === "/nodes/create",
                                        nav.length,
                                    )}
                                    {message !== "" && " │ "}
                                </span>
                                {message !== "" && (
                                    <span className="selectable text-fg">{message}</span>
                                )}
                            </span>
                            <span className="flex items-center gap-[1ch]">
                                {liveness !== "live" && (
                                    <button
                                        type="button"
                                        className="cursor-pointer text-yellow hover:text-fg"
                                        title="Refresh now"
                                        onClick={() => {
                                            resetPollBackoff();
                                            void queryClient.invalidateQueries();
                                        }}
                                    >
                                        live updates paused
                                    </button>
                                )}{" "}
                                {/* The phone header already shows the Gateway and its status. */}
                                <span className="hidden md:inline">{gateway}</span>
                                <span
                                    role="status"
                                    aria-label={status}
                                    title={status}
                                    className={`hidden size-[8px] rounded-full md:inline-block ${
                                        liveness === "live"
                                            ? "bg-green"
                                            : liveness === "reconnecting"
                                              ? "animate-pulse bg-yellow"
                                              : "border border-dim"
                                    }`}
                                />
                            </span>
                        </footer>
                    )}
                    <MenuPopup />
                    <Modal />
                </div>
            </div>
        </PageHeaderSlot.Provider>
    );
}
