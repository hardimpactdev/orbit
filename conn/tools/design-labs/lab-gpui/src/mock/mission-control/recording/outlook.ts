// What is coming: when a disk is full and when an AI provider's limit is used up, each at the rate of now.
import { PROVIDERS, type Account, type Provider } from "../ai-router/fixture";
import { NODE_RECORDS } from "../nodes/fixture";

const MINUTE = 60_000;
/** The fixtures' clock when the page loads. Nothing here counts seconds. */
export const NOW = Date.parse("2026-12-29T14:32:00Z");
/** The time that the chart of what is ahead shows. */
export const AHEAD_DAYS = 7;

/** A disk that is full within this many days needs a look. */
const SOON = 30;
export interface Filling {
  readonly days: number;
  readonly words: string;
  /** The same beside a name. */
  readonly left: string;
  readonly soon: boolean;
}
/** `used` from 0 to 1, `size` and what it gains in a day in the same unit. */
export function fillingOf(used: number, size: number, daily: number): Filling {
  const days = daily > 0 ? (size * (1 - used)) / daily : Infinity;
  const months = Math.round(days / 30.4);
  const time = days < 1.5 ? "a day" : days < 60 ? `${Math.round(days)} days` : months < 12 ? `${months} months` : "over a year";
  return { days, soon: days < SOON, words: months < 12 ? `full in ${time}` : "over a year left", left: `${time} left` };
}

export interface Limit {
  readonly label: string;
  /** From 0 to 1, the mean of the accounts that are on: what the AI router's page does not have as left. */
  readonly used: number;
  /** What an even use would have come to by now. */
  readonly even?: number | undefined;
  readonly resets?: number | undefined;
  /** When it is used up, where that is before it starts again. */
  readonly out?: number | undefined;
}
export interface Outlook {
  readonly id: string;
  readonly name: string;
  /** Shortest window first. */
  readonly limits: readonly Limit[];
}
const mean = (values: readonly number[]) => values.reduce((sum, value) => sum + value, 0) / values.length;

function limitOf(accounts: readonly Account[], label: string): Limit {
  const windows = accounts.flatMap((account) => account.windows.filter((window) => window.label === label));
  const left = mean(windows.map(({ remaining }) => remaining)) / 100;
  const used = 1 - Math.round(left * 100) / 100;
  const timed = windows.filter(({ resetsIn }) => resetsIn !== undefined);
  if (timed.length < windows.length) return { label, used };
  /** What an account uses in a minute since its window began. */
  const rate = mean(timed.map(({ remaining, resetsIn, hours }) => (100 - remaining) / 100 / Math.max(1, hours * 60 - resetsIn!)));
  const resetsIn = Math.min(...timed.map((window) => window.resetsIn!));
  const outIn = rate > 0 ? left / rate : Infinity;
  return {
    label,
    used,
    even: mean(timed.map((window) => 1 - window.resetsIn! / (window.hours * 60))),
    resets: NOW + resetsIn * MINUTE,
    out: outIn < resetsIn ? NOW + outIn * MINUTE : undefined,
  };
}

/** The limits of the accounts that are on, together: shortest window first. */
export function limitsOf(accounts: readonly Account[]): readonly Limit[] {
  const on = accounts.filter((account) => !account.disabled && account.windows.length > 0);
  return [...new Set(on.flatMap((account) => account.windows.map((window) => window.label)))].map((label) => limitOf(on, label));
}
/** The providers as the state of the fleet has them: in a calm week none of them runs out. */
export const providersIn = (calm: boolean): readonly Provider[] => PROVIDERS.map((provider) => ({ ...provider, accounts: accountsIn(provider.accounts, calm) }));
/** Those that report a limit, the fullest first. */
export const outlooks = (providers: readonly Provider[]): readonly Outlook[] => inOrder(providers);
/** The same of each account by itself. */
export const accountOutlooks = (accounts: readonly Account[]): readonly Outlook[] => inOrder(accounts.map((account) => ({ id: account.id, name: account.id, accounts: [account] })));

const accountsIn = (accounts: readonly Account[], calm: boolean): readonly Account[] =>
  calm ? accounts.map(({ error: _, ...account }) => ({ ...account, windows: account.windows.map((window) => ({ ...window, remaining: Math.max(window.remaining, 62 + (window.remaining % 20)) })) })) : accounts;
function inOrder(all: readonly { readonly id: string; readonly name: string; readonly accounts: readonly Account[] }[]): readonly Outlook[] {
  return all
    .flatMap(({ id, name, accounts }): Outlook[] => {
      const limits = limitsOf(accounts);
      return limits.length ? [{ id, name, limits }] : [];
    })
    .sort((a, b) => b.limits.at(-1)!.used - a.limits.at(-1)!.used);
}
/** The limit that leaves a provider out for longest. */
export const worstLimit = ({ limits }: Outlook) =>
  [...limits].filter(({ out }) => out !== undefined).sort((a, b) => b.resets! - b.out! - (a.resets! - a.out!))[0];

/** The machines that nothing measures, and why. In a `calm` fleet none of them is gone. */
export const unmeasured = (calm: boolean) =>
  NODE_RECORDS.get()
    .filter((node) => !node.metrics)
    .map(({ id, name, connection }) => ({ id, name, why: connection === "Offline" && !calm ? "offline" : "not measured" }));
