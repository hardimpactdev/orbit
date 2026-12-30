import { Status, stateOf } from "../shared";
import type { Route } from "./fixture";

const LABELS = { active: "Active", pending: "Pending", removing: "Removing", failed: "Failed" } as const;

/** A route's state: plain words while it works, an icon when it does not or not yet. */
export const RouteStatus = ({ route }: { route: Route }) => (
  <Status state={stateOf(LABELS[route.status])}>{LABELS[route.status]}</Status>
);
