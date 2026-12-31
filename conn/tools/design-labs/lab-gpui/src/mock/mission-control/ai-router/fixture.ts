// The AI router page's invented records: the providers whose accounts it pools, and how much of their limits is left, as each of them
// reports it. The pages say how much is used.

/** A quota that starts again after `hours`. */
export interface QuotaWindow {
  readonly label: string;
  readonly hours: number;
  /** What is left, in percent. */
  readonly remaining: number;
  /** Minutes until it starts again; none when the provider did not say. */
  readonly resetsIn?: number;
}

export interface Account {
  readonly id: string;
  readonly label: string;
  readonly disabled: boolean;
  readonly windows: readonly QuotaWindow[];
  /** Why its quota could not be read. */
  readonly error?: string;
}

export interface Provider {
  readonly id: string;
  readonly name: string;
  readonly icon: string;
  readonly accounts: readonly Account[];
}

const at = (days: number, hours: number, minutes = 0) => (days * 24 + hours) * 60 + minutes;
const short = (remaining: number, resetsIn: number): QuotaWindow => ({ label: "5h", hours: 5, remaining, resetsIn });
const week = (remaining: number, resetsIn: number): QuotaWindow => ({ label: "7d", hours: 168, remaining, resetsIn });

export const PROVIDERS: readonly Provider[] = [
  {
    id: "claude",
    name: "Claude",
    icon: "claude",
    accounts: [
      { id: "claude-team-a", label: "team-a@example.com", disabled: false, windows: [short(74, at(0, 2, 10)), week(68, at(4, 3))] },
      { id: "claude-team-b", label: "team-b@example.com", disabled: false, windows: [short(52, at(0, 1, 25)), week(41, at(2, 6))] },
      { id: "claude-agents", label: "agents@example.com", disabled: false, windows: [short(66, at(0, 3, 5)), week(57, at(3, 11))] },
      { id: "claude-spare", label: "spare@example.com", disabled: true, windows: [short(100, at(0, 5)), week(96, at(6, 2))] },
    ],
  },
  {
    id: "codex",
    name: "Codex",
    icon: "openai",
    accounts: [
      { id: "codex-team-a", label: "team-a@example.com", disabled: false, windows: [short(31, at(0, 3, 40)), week(22, at(4, 20))] },
      { id: "codex-agents", label: "agents@example.com", disabled: false, windows: [short(18, at(0, 2, 50)), week(9, at(3, 14))] },
    ],
  },
  {
    id: "antigravity",
    name: "Antigravity",
    icon: "antigravity",
    accounts: [
      { id: "antigravity-team-a", label: "team-a@example.com", disabled: false, windows: [short(88, at(0, 3, 15)), week(81, at(5, 1))] },
    ],
  },
  {
    id: "grok",
    name: "Grok",
    icon: "grok",
    accounts: [
      {
        id: "grok-team-a",
        label: "team-a@example.com",
        disabled: false,
        windows: [{ label: "Daily", hours: 24, remaining: 63, resetsIn: at(0, 9, 30) }],
      },
      { id: "grok-agents", label: "agents@example.com", disabled: false, windows: [], error: "Sign-in expired" },
    ],
  },
  {
    id: "kimi",
    name: "Kimi",
    icon: "ai",
    accounts: [{ id: "kimi-team-a", label: "team-a@example.com", disabled: false, windows: [] }],
  },
];

/** When the accounts were asked last. */
export const COLLECTED_AT = Date.parse("2026-12-29T14:02:00Z");
