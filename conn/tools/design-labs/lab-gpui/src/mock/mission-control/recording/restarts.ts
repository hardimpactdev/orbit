// When each process was started again: by a deployment, by a person, or because it had crashed. A process that keeps its
// memory gives it back then, so its line falls where the restarts' row has a column.
import type { Process } from "../processes/fixture";
import { hash, HOURS } from "./clock";
import { DEPLOYS, ORDERS } from "./history";

export interface Restart {
  readonly process: string;
  readonly back: number;
  readonly crashed: boolean;
}
/** Hours back. One that is down now was started again and again until systemd gave up. */
const CRASHES: Readonly<Record<string, readonly number[]>> = {
  "ledger-dev-queue": [5, 5, 5, 5, 5, 29, 77],
  "lumen-production-horizon": [18, 61, 108, 149, 214, 301, 377],
  "orbit-dev-vite": [26, 74, 75, 121],
  "relay-production-queue": [76, 76, 77, 402],
};
const numberOf = (id: string) => [...id].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 9973, 7);

/** Those of these processes, in no order. */
export function restartsOf(processes: readonly Process[], calm = false): readonly Restart[] {
  const ids = new Set(processes.map(({ id }) => id));
  const by = new Map<string, readonly Process[]>();
  for (const process of processes) by.set(process.owner.id, [...(by.get(process.owner.id) ?? []), process]);
  const known = new Set(DEPLOYS.map(({ project }) => `${project}-production`));
  const own = processes.filter(({ owner }) => known.has(owner.id));
  return [
    // A deployment starts all processes of its instance again once it is live
    ...DEPLOYS.filter(({ failed, running }) => !failed && !running).flatMap(({ project, back }) => (by.get(`${project}-production`) ?? []).map(({ id }) => ({ process: id, back, crashed: false }))),
    ...ORDERS.filter(({ kind, back }) => kind === "process.restart" && back < HOURS).flatMap(({ back }, index) => {
      const process = index ? own[Math.floor(hash(index, back, 93) * own.length)]?.id : "orbit-production-horizon";
      return process && ids.has(process) ? [{ process, back, crashed: false }] : [];
    }),
    ...Object.entries(CRASHES).flatMap(([process, times]) => (ids.has(process) ? times : []).filter((back) => !(calm && back < 60)).map((back) => ({ process, back, crashed: true }))),
    // In a larger fleet every site goes live about once a day
    ...processes
      .filter(({ owner }) => owner.id.endsWith("-production") && !known.has(owner.id))
      .flatMap(({ id, owner }) => Array.from({ length: Math.ceil(HOURS / 26) }, (_, index) => ({ process: id, back: Math.floor((index + hash(numberOf(owner.id), index, 94)) * 26), crashed: false }))),
  ].filter(({ back }) => back < HOURS);
}

const seen = new Map<string, readonly number[]>();
/** How many hours a process had run at a moment since it was last started again. */
export function runningFor(process: Process, back: number) {
  let times = seen.get(process.id);
  if (!times) seen.set(process.id, (times = restartsOf([process]).map((restart) => restart.back).sort((a, b) => a - b)));
  const last = times.find((time) => time >= back);
  return (last ?? HOURS) - back;
}
