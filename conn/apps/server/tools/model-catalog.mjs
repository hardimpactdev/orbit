// A Hub catalog in a server's state folder, for a check whose server runs no status probe.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

/** Written before the server starts: it accepts `id` on `provider`'s instances by exact ID. */
export const storeModelCatalog = (stateDir, provider, id) =>
  NodeFS.writeFileSync(
    NodePath.join(stateDir, "model-manifest.json"),
    JSON.stringify({
      fetchedAtMs: 0,
      revision: 1,
      catalog: { schema_version: 1, revision: 1, families: [], models: [{ provider, id, legacy: true }] },
    }),
  );
