import { useState } from "react";
import { BatteryCharging, Moon, Search, Sun, Wifi } from "lucide-react";
import { OrbitFlyout } from "./components/flyout/OrbitFlyout";
import { OnboardingWindow } from "./components/OnboardingWindow";
import { OrbitIcon } from "./components/OrbitIcon";
import { SCENARIOS, type ScenarioId } from "./data";

export function App() {
  const [scenario, setScenario] = useState<ScenarioId>("healthy");
  const [popoverOpen, setPopoverOpen] = useState(true);
  const [appearance, setAppearance] = useState<"dark" | "light">("dark");

  const isOnboarding =
    scenario === "enroll-on-net" ||
    scenario === "enroll-unknown-ip" ||
    scenario === "enroll-off-net";
  const activeMeta = SCENARIOS.find((s) => s.id === scenario)!;
  const showMenuDot = !isOnboarding && (scenario === "offline" || scenario === "maintenance");

  return (
    <div
      className={`relative flex h-screen w-screen flex-col overflow-hidden transition-colors ${
        appearance === "dark"
          ? "bg-[radial-gradient(ellipse_at_top,_#1e293b_0%,_#0f172a_45%,_#09090b_100%)]"
          : "bg-[radial-gradient(ellipse_at_top,_#e2e8f0_0%,_#cbd5e1_50%,_#94a3b8_100%)]"
      }`}
    >
      {/* Simulated macOS Menu Bar */}
      <header className="macos-menubar z-30 flex h-7 w-full items-center justify-between border-b border-white/10 px-4 text-xs text-white/90 select-none">
        <div className="flex items-center gap-4">
          <span className="font-semibold"></span>
          <span className="font-semibold">Finder</span>
          <span className="text-white/70">File</span>
          <span className="text-white/70">Edit</span>
          <span className="text-white/70">View</span>
          <span className="text-white/70">Window</span>
        </div>

        <div className="flex items-center gap-3">
          {/* Orbit Menu Bar Icon */}
          <button
            type="button"
            onClick={() => setPopoverOpen((o) => !o)}
            title="Orbit Status"
            className={`relative flex items-center rounded px-1.5 py-1 transition ${
              !isOnboarding && popoverOpen ? "bg-white/20" : "hover:bg-white/10"
            }`}
          >
            <OrbitIcon className="h-3 w-5" />
            {showMenuDot && (
              <span
                className={`absolute top-0.5 right-0.5 h-1.5 w-1.5 rounded-full ring-1 ring-black/60 ${
                  scenario === "offline" ? "bg-amber-400" : "animate-pulse bg-white"
                }`}
              />
            )}
          </button>

          <BatteryCharging className="h-3.5 w-3.5 text-white/80" />
          <Wifi className="h-3.5 w-3.5 text-white/80" />
          <Search className="h-3.5 w-3.5 text-white/80" />
          <span className="text-[11px] font-medium text-white/90">Wed 4:05 PM</span>
        </div>
      </header>

      {/* Desktop Canvas */}
      <main className="relative flex flex-1 items-center justify-center p-6">
        {isOnboarding ? (
          <OnboardingWindow
            key={scenario}
            appearance={appearance}
            mode={
              scenario === "enroll-off-net"
                ? "off-net"
                : scenario === "enroll-unknown-ip"
                  ? "unknown-ip"
                  : "on-net"
            }
            onComplete={() => {
              setScenario("healthy");
              setPopoverOpen(true);
            }}
          />
        ) : (
          popoverOpen && (
            <div className="absolute top-1.5 right-24 z-20">
              <OrbitFlyout key={scenario} scenario={scenario} appearance={appearance} />
            </div>
          )
        )}
      </main>

      {/* Floating Lab Scenario Switcher */}
      <footer className="z-30 flex justify-center pb-5">
        <div className="macos-glass flex flex-col items-center gap-2 rounded-2xl border border-white/15 px-3 py-2.5 shadow-2xl">
          <div className="flex flex-wrap items-center justify-center gap-1.5">
            {SCENARIOS.map((item) => (
              <button
                key={item.id}
                type="button"
                onClick={() => {
                  setScenario(item.id);
                  if (
                    item.id !== "enroll-on-net" &&
                    item.id !== "enroll-unknown-ip" &&
                    item.id !== "enroll-off-net"
                  ) {
                    setPopoverOpen(true);
                  }
                }}
                className={`rounded-lg px-2.5 py-1 text-xs transition ${
                  scenario === item.id
                    ? "bg-sky-500 font-medium text-white shadow-sm"
                    : "text-neutral-300 hover:bg-white/10 hover:text-white"
                }`}
              >
                {item.short}
              </button>
            ))}
            <div className="mx-1 h-4 w-px bg-white/15" />
            <button
              type="button"
              onClick={() => setAppearance((a) => (a === "dark" ? "light" : "dark"))}
              className="flex items-center gap-1 rounded-lg px-2 py-1 text-xs text-neutral-300 hover:bg-white/10 hover:text-white"
              title="Toggle Light / Dark appearance"
            >
              {appearance === "dark" ? <Sun className="h-3.5 w-3.5" /> : <Moon className="h-3.5 w-3.5" />}
              {appearance === "dark" ? "Light" : "Dark"}
            </button>
          </div>
          <p className="text-[11px] text-neutral-400">{activeMeta.description}</p>
        </div>
      </footer>
    </div>
  );
}
