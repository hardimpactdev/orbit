import { Container, Database, Ghost, KeyRound, Layers, Lock, Zap } from "lucide-react";
import type { ReactNode } from "react";
import { OrbitIcon } from "../OrbitIcon";
import { Tile } from "./kit";

// Stand-ins for real icons. The native panel draws casks with KitInstalledAppIcon (the app's own
// icon) and ships brand marks for the processes it knows; everything else gets a neutral tile.

function BrandTile({ from, to, children }: { from: string; to: string; children: ReactNode }) {
  return (
    <span
      className="grid size-[26px] place-items-center rounded-[6px] text-white shadow-[inset_0_0_0_0.5px_rgba(255,255,255,0.14)]"
      style={{ background: `linear-gradient(to bottom, ${from}, ${to})` }}
    >
      {children}
    </span>
  );
}

function OrbitTile() {
  return (
    <BrandTile from="#3a3a40" to="#17171b">
      <OrbitIcon className="h-[8px] w-[15px]" />
    </BrandTile>
  );
}

export function ToolIcon({ name }: { name: string }) {
  switch (name) {
    case "orbit-agent":
      return <OrbitTile />;
    case "ghostty":
      return (
        <BrandTile from="#3b3b44" to="#16161c">
          <Ghost className="size-[15px]" strokeWidth={2.2} />
        </BrandTile>
      );
    case "1password":
      return (
        <BrandTile from="#2f8cff" to="#0a5fd6">
          <KeyRound className="size-[14px]" strokeWidth={2.4} />
        </BrandTile>
      );
    case "docker":
      return (
        <BrandTile from="#2f7bf5" to="#1d5fd0">
          <Container className="size-[14px]" strokeWidth={2.2} />
        </BrandTile>
      );
    case "raycast":
      return (
        <BrandTile from="#ff6b6b" to="#e0393e">
          <Zap className="size-[14px]" strokeWidth={2.4} />
        </BrandTile>
      );
    default:
      return <Tile icon="command-line" />;
  }
}

function TailscaleDots() {
  return (
    <svg viewBox="0 0 12 12" className="size-[12px]" fill="currentColor" aria-hidden="true">
      {[2, 6, 10].flatMap((y) =>
        [2, 6, 10].map((x) => (
          <circle key={`${x}${y}`} cx={x} cy={y} r={1.35} opacity={y === 2 || (y === 10 && x !== 6) ? 0.4 : 1} />
        )),
      )}
    </svg>
  );
}

export function ProcessIcon({ name }: { name: string }) {
  switch (name) {
    case "orbit-agent":
      return <OrbitTile />;
    case "postgresql@17":
      return (
        <BrandTile from="#4a82b8" to="#2f6191">
          <Database className="size-[14px]" strokeWidth={2.2} />
        </BrandTile>
      );
    case "redis":
      return (
        <BrandTile from="#ec4b3f" to="#c62a20">
          <Layers className="size-[14px]" strokeWidth={2.2} />
        </BrandTile>
      );
    case "php-fpm":
      return (
        <BrandTile from="#8c90c8" to="#6267a6">
          <span className="text-[9px] font-bold tracking-[-0.02em] italic">php</span>
        </BrandTile>
      );
    case "caddy":
      return (
        <BrandTile from="#2fb36c" to="#1a8a4d">
          <Lock className="size-[13px]" strokeWidth={2.4} />
        </BrandTile>
      );
    case "tailscaled":
      return (
        <BrandTile from="#2d2d2d" to="#141414">
          <TailscaleDots />
        </BrandTile>
      );
    default:
      return <Tile icon="server" />;
  }
}
