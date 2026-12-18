// Imported by the vitest files the comparators write into an upstream T3 checkout. Upstream
// #55591 (68e94006f) dropped the V2 suffix from adapter exports (`makeClaudeAdapterV2` became
// `makeClaudeAdapter`, `ProviderAdapterV2RuntimePolicy` became `ProviderAdapterRuntimePolicy`),
// and #50768 moved some of them into `*AdapterSupport.ts` modules. `t3Export` finds one export
// under either name in any of the given modules. It throws when the export is missing, or when
// the names give different values, so a comparator never runs on a guessed binding.
//
// `T3_EXPORT_IMPORT` is the line that imports `t3Export` in a generated source file.
import * as NodeURL from "node:url";

export function t3Export(modules, current, legacy = current) {
  const values = new Set();
  for (const module of modules) {
    for (const name of new Set([current, legacy])) {
      if (module != null && name in module && module[name] !== undefined) values.add(module[name]);
    }
  }
  if (values.size === 1) return values.values().next().value;
  const names = current === legacy ? current : `${current} or ${legacy}`;
  throw new Error(
    values.size === 0
      ? `Upstream T3 has no export ${names}.`
      : `Upstream T3 exports ${names} with different values.`,
  );
}

export const T3_EXPORT_IMPORT = `import { t3Export } from ${JSON.stringify(NodeURL.pathToFileURL(NodeURL.fileURLToPath(import.meta.url)).href)};\n`;
