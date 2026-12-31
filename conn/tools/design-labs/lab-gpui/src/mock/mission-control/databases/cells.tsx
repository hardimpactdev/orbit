// What the list and a server's page say of a database in the same words.
import { NOW } from "../recording/outlook";
import { moment } from "../recording/words";
import { healthState, nodeById, stateOf, Status } from "../shared";
import { isCache, type Database, type DatabaseServer } from "./fixture";

export const nodeName = (id: string) => nodeById(id)?.name ?? id;
/** A server that stands still is down, and so is what it holds. */
export const DatabaseStatus = ({ status }: Pick<DatabaseServer, "status">) => <Status state={status === "Stopped" ? healthState("broken") : stateOf(status)}>{status}</Status>;

/** Only what is in production asks for a backup. A cache has none on purpose. */
export function LastBackup({ database, at }: { database: Database; at: number | undefined }) {
  if (at !== undefined) return moment(at, NOW);
  if (isCache(database)) return <span data-tip="A cache is not backed up">—</span>;
  return database.production ? <Status state="attention">No backup</Status> : "Never";
}
