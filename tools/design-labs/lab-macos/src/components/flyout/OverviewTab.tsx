import { useEffect, useState, type ReactNode } from "react";
import { MOCK_NETWORKS, MOCK_PROCESSES, MOCK_TOOLS } from "../../data";
import { HeroIcon, type HeroIconName } from "../HeroIcon";
import { OrbitIcon } from "../OrbitIcon";
import { FactRow, Hairline, Row, Rows, Tile } from "./kit";
import type { OrbitState } from "./state";

// Overview: one list of facts about this Mac, the Orbit network first.
// Switching networks, automatic maintenance and the agent version live in the "…" menu.

export function OverviewTab({
  state,
  onShowTools,
  onShowProcesses,
}: {
  state: OrbitState;
  onShowTools: () => void;
  onShowProcesses: () => void;
}) {
  const { network, online, progress } = state;
  const activeNet = MOCK_NETWORKS.find((n) => n.id === network.activeId);
  const connectingNet = MOCK_NETWORKS.find((n) => n.id === network.connectingId);

  const orbitValue = connectingNet ? (
    "Connecting…"
  ) : !activeNet ? (
    "Not connected"
  ) : network.reachable ? (
    activeNet.name
  ) : (
    <span className="inline-flex items-center gap-1.5">
      <HeroIcon name="exclamation-circle" size={12} className="text-kit-warning" />
      Can't reach gateway.orbit
    </span>
  );

  return (
    <>
      <Resources state={state} />
      <Hairline />

      <Rows>
        <FactRow
          icon={
            <span className="grid size-[26px] place-items-center rounded-[6px] bg-kit-tile text-kit-secondary">
              <OrbitIcon className={`h-[8px] w-[15px] ${connectingNet ? "animate-pulse" : ""}`} />
            </span>
          }
          title="Orbit"
          value={orbitValue}
          copy={false}
        />
        <FactRow icon={<Tile icon="computer-desktop" />} title="Node" value="nicks-macbook" />
        <FactRow
          icon={<Tile icon="globe-alt" />}
          title="IP address"
          value={activeNet && online ? activeNet.ip : "—"}
          copy={!!activeNet && online}
        />
        <FactRow icon={<Tile icon="information-circle" />} title="macOS" value="15.4 (24E248)" />
        <CountRow
          icon="wrench-screwdriver"
          title="Tools"
          count={MOCK_TOOLS.length}
          extra={
            progress.pending > 0 && (
              <span className="flex items-center gap-1" title={`${progress.pending} updates outstanding`}>
                <HeroIcon name="arrow-down-circle" size={11} />
                {progress.pending}
              </span>
            )
          }
          onClick={onShowTools}
        />
        <CountRow icon="server-stack" title="Processes" count={MOCK_PROCESSES.length} onClick={onShowProcesses} />
      </Rows>
    </>
  );
}

/** Live CPU, memory and disk use across the full width. */
function Resources({ state }: { state: OrbitState }) {
  const [cpu, setCpu] = useState(18);
  const [memory, setMemory] = useState(42);
  const disk = 61;

  // The agent samples every few seconds; the lab drifts the numbers to show it is live.
  useEffect(() => {
    const timer = setInterval(() => {
      setCpu((v) => Math.min(95, Math.max(4, v + Math.round((Math.random() - 0.5) * 14))));
      setMemory((v) => Math.min(80, Math.max(36, v + Math.round((Math.random() - 0.5) * 4))));
    }, 2000);
    return () => clearInterval(timer);
  }, []);

  return (
    <div className="flex items-center gap-5 py-3 pr-3 pl-[15px]">
      <div className="flex flex-1 items-center justify-between gap-2">
        <Status state={state} />
        <Meter label="CPU" value={cpu} />
        <Meter label="Mem" value={memory} />
        <Meter label="Disk" value={disk} />
      </div>
    </div>
  );
}

/** A ring gauge, then the label above its percentage. Above 85 % the ring turns yellow. */
/** A usage ring in system cyan; yellow at 85 % and up. */
function Meter({ label, value }: { label: string; value: number }) {
  const high = value >= 85;
  const r = 10;
  const circumference = 2 * Math.PI * r;
  return (
    <span className="flex min-w-0 items-center gap-2" title={`${label} ${value}%`}>
      <svg viewBox="0 0 24 24" className="size-[24px] shrink-0 -rotate-90" aria-hidden="true">
        <circle cx="12" cy="12" r={r} fill="none" stroke="var(--kit-tile)" strokeWidth="2.5" />
        <circle
          cx="12"
          cy="12"
          r={r}
          fill="none"
          strokeWidth="2.5"
          strokeLinecap="round"
          stroke={high ? "var(--kit-warning)" : "var(--kit-meter)"}
          className="transition-[stroke-dashoffset] duration-500"
          strokeDasharray={circumference}
          strokeDashoffset={circumference * (1 - value / 100)}
        />
      </svg>
      <span className="min-w-0">
        <span className="block truncate text-[11px] leading-[14px] text-kit-secondary">{label}</span>
        <span
          className={`block text-[13px] leading-[16px] tabular-nums ${high ? "text-kit-warning" : "text-kit-primary"}`}
        >
          {value}%
        </span>
      </span>
    </span>
  );
}

/**
 * The node's overall state as a fourth stat: a coloured light the size of the rings, with a
 * translucent border as thick as their stroke. Problems outrank work in progress.
 */
const STATUS_LABELS = ["OK", "Offline", "Attention", "Updating", "Connecting"];

function Status({ state }: { state: OrbitState }) {
  const { network, online, progress } = state;
  const [color, label, mark, pulse] = network.connectingId
    ? ["var(--kit-secondary)", "Connecting", null, true]
    : !online
      ? ["var(--kit-warning)", "Offline", "alert", false]
      : progress.waiting
        ? ["var(--kit-warning)", "Attention", "alert", false]
        : progress.inFlight
          ? ["var(--kit-secondary)", "Updating", null, true]
          : ["var(--kit-success)", "OK", "check", false];
  return (
    <span className="flex shrink-0 items-center gap-2">
      {/* Drawn at 26 pt: its soft rim makes it read smaller than the 24 pt rings. */}
      <svg viewBox="0 0 24 24" className={`-mx-px size-[26px] shrink-0 ${pulse ? "animate-pulse" : ""}`} aria-hidden="true">
        <circle cx="12" cy="12" r="10" fill="none" stroke={color} strokeOpacity="0.3" strokeWidth="2.5" />
        {/* The dot meets the inside edge of the ring: no gap. */}
        <circle cx="12" cy="12" r="8.75" fill={color} />
        {mark === "check" && (
          <path d="M8.4 12.2l2.5 2.5 4.7-5.2" fill="none" stroke="white" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
        )}
        {/* Dark on yellow: white would not read. */}
        {mark === "alert" && (
          <>
            <path d="M12 7.6v5.2" stroke="rgb(0 0 0 / 0.78)" strokeWidth="2.2" strokeLinecap="round" />
            <circle cx="12" cy="16.1" r="1.25" fill="rgb(0 0 0 / 0.78)" />
          </>
        )}
      </svg>
      <span>
        <span className="block text-[11px] leading-[14px] text-kit-secondary">Status</span>
        {/* Every label sits in the same cell, so the stat is always as wide as the longest. */}
        <span className="grid text-[13px] leading-[16px]">
          {STATUS_LABELS.map((l) => (
            <span key={l} className={`[grid-area:1/1] ${l === label ? "" : "invisible"}`} aria-hidden={l !== label}>
              {l}
            </span>
          ))}
        </span>
      </span>
    </span>
  );
}

/** A count Orbit keeps for this node; the row opens the tab that lists them. */
function CountRow({
  icon,
  title,
  count,
  extra,
  onClick,
}: {
  icon: HeroIconName;
  title: string;
  count: number;
  /** A second figure after the count, such as outstanding updates. */
  extra?: ReactNode;
  onClick: () => void;
}) {
  return (
    <Row
      onClick={onClick}
      leading={<Tile icon={icon} />}
      title={title}
      trailing={
        <span className="flex min-w-8 items-center justify-end gap-2 text-[13px] leading-[16px] text-kit-secondary tabular-nums">
          {count}
          {extra && (
            <>
              <span className="text-kit-tertiary">/</span>
              {extra}
            </>
          )}
        </span>
      }
    />
  );
}
