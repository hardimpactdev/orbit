// All that the rows of the pages count, one by one: the orders of `fixture.ts`, and those of the sixty days before, made
// from the same hours that the charts are drawn from. So a number over the list is as many lines in it.
import { generatedName, hexOf } from "../../generatedName";
import { hash, MINUTES, startOf, THIS_HOUR } from "../recording/clock";
import { ORDERS, type Order, type Scene } from "../recording/history";
import { SCHEDULES } from "../schedules/fixture";
import { instanceById } from "../shared/fleet";
import { isFailed, isTurn, on, operation, OPERATIONS, type Operation, type Target } from "./fixture";

const HOUR = 3_600_000;
const LOADED = THIS_HOUR + MINUTES * 60_000;
const BACKUPS = SCHEDULES.filter(({ owner, name }) => name === "backup" && owner.type === "instance").map(({ id }) => id);
const WORKERS = ["orbit-production-horizon", "harbor-production-queue", "orbit-production-reverb"];

/** A task of those days, and the instance that it had. */
const taskAt = (back: number) => 488 - Math.floor(back / 5);
function instanceAt(back: number): Target {
  const id = `task-${taskAt(back)}`;
  return { ...on("instance", id), ...(!instanceById(id) && { gone: `orbit/${generatedName(taskAt(back))}` }) };
}
const pick = <T>(list: readonly T[], seed: number) => list[Math.floor(hash(seed, 71) * list.length)]!;
type Rest = Parameters<typeof operation>[8];
/** How one of a kind goes wrong, and at which step. */
const WRONG: Readonly<Record<string, Rest>> = {
  "instance.deploy": { at: 2, errorCode: "deployment.step_failed", error: "npm run build exited 1", stderr: ["error during build:", "Could not resolve \"./charts\" from \"resources/js/app.ts\""] },
  "tasks.check": { at: 1, errorCode: "operation.interrupted", error: "The node restarted while the checks ran." },
  "node.converge": { at: 1, errorCode: "operation.interrupted", error: "The node restarted before it had answered." },
  "instance.create": { at: 0, errorCode: "instance.container_seed_failed", error: "The seed could not be copied." },
  "instance.wake": { at: 0, errorCode: "instance.host_unavailable", error: "The node has no memory left for this instance." },
  "schedule.run": { at: 0, errorCode: "schedule.failed", error: "The command exited 1." },
  "process.restart": { at: 1, errorCode: "process.restart_failed", error: "The unit did not start." },
};
function made(id: number, { kind, node, project, at, back, failed, took }: Order): Operation {
  const target =
    kind === "instance.deploy" ? on("instance", `${project}-production`)
    : kind === "tasks.check" ? on("task", String(taskAt(back)))
    : kind === "node.converge" ? on("node", node)
    : kind === "schedule.run" ? on("schedule", pick(BACKUPS, id))
    : kind === "process.restart" ? on("process", pick(WORKERS, id))
    : instanceAt(back);
  const [by, from] = kind === "process.restart" || (kind === "instance.deploy" && hash(id, 72) < 0.3) ? ["dev-one", "node-2"] : ["tasks.check", "instance.create", "instance.wake"].includes(kind) ? ["orbit-agent", "node-1"] : ["orbit-hub", undefined];
  return operation(id, kind, target, failed ? (WRONG[kind]!.errorCode === "operation.interrupted" ? "interrupted" : "failed") : "succeeded", (LOADED - at) / 1000, took, by!, from, {
    ...(failed && WRONG[kind]),
    ...(kind === "instance.deploy" && { input: { branch: "main", commit: hexOf(id, 12) } }),
  });
}
/** Everything the Hub kept, the newest first. Those of `fixture.ts` have their numbers, the others those between. */
export const KEPT: readonly Operation[] = (() => {
  const own = OPERATIONS.filter((entry) => !isTurn(entry)).length;
  const all = [...OPERATIONS.map((entry) => ({ at: entry.created, entry })), ...ORDERS.slice(own).map((order) => ({ at: order.at, order }))].sort((a, b) => b.at - a.at);
  let id = all.length ? OPERATIONS[0]!.id + 1 : 0;
  return all.map((item) => {
    if ("entry" in item) return (id = item.entry.id), item.entry;
    return made(--id, item.order);
  });
})();

/** One that went well after all. */
const healed = (entry: Operation): Operation => ({
  ...entry,
  status: "succeeded",
  failedStep: undefined,
  errorCode: undefined,
  error: undefined,
  steps: entry.steps.map((step) => ({ ...step, status: "succeeded", started: step.started ?? entry.finished, finished: step.finished ?? entry.finished, errorCode: undefined, error: undefined, stderr: undefined })),
});
/** They as the state of the fleet has them: none failed of late in a calm one, and a new one has those since then. */
export const operationsIn = (all: readonly Operation[], { calm = false, fresh = false }: Scene): readonly Operation[] =>
  all.filter(({ created }) => !fresh || created >= startOf(1)).map((entry) => (calm && isFailed(entry) && entry.created >= startOf(59) ? healed(entry) : entry));

/** A bad day: the checks take more than twice as long since Thursday, and one of them has not ended. */
export const slowed = (all: readonly Operation[]): readonly Operation[] =>
  all.map((entry) => {
    if (entry.kind !== "tasks.check" || entry.finished === undefined || entry.created < LOADED - 122 * HOUR) return entry;
    if (entry.id === 8835) return { ...entry, status: "running", currentStep: "run checks", finished: undefined, result: undefined, sequence: 3, steps: entry.steps.map((step, index) => (index === 1 ? { ...step, status: "running", finished: undefined, output: ["9 checks started", "8 of 9 passed"] } : index > 1 ? { name: step.name, status: "pending" } : step)) };
    const longer = (time: number | undefined) => time && entry.started! + (time - entry.started!) * 2.3;
    return { ...entry, finished: longer(entry.finished), steps: entry.steps.map((step) => ({ ...step, started: longer(step.started), finished: longer(step.finished) })) };
  });
