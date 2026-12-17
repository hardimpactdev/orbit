import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { ICON_NAMES } from "../src/lib/presentation";

const PANEL = join(import.meta.dir, "..");
const BUNDLED = join(PANEL, "src/assets/superhero");
const SOURCE = join(PANEL, "../../crates/conn-assets/assets/icons/superhero/16/solid");

function sourceFiles(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? sourceFiles(path) : [path];
  });
}

describe("bundled superheroicons", () => {
  test("every icon is a verbatim copy of Conn's 16/solid glyph", () => {
    for (const name of ICON_NAMES) {
      const bundled = readFileSync(join(BUNDLED, `${name}.svg`), "utf8");
      const source = readFileSync(join(SOURCE, `${name}.svg`), "utf8");
      expect(bundled).toBe(source);
    }
  });

  test("bundles only the icons the panel names", () => {
    const svgs = readdirSync(BUNDLED)
      .filter((file) => file.endsWith(".svg"))
      .map((file) => file.slice(0, -4))
      .sort();
    expect(svgs).toEqual([...ICON_NAMES].sort());
    expect(existsSync(join(BUNDLED, "PROVENANCE.md"))).toBe(true);
  });

  test("the panel no longer depends on lucide-react", () => {
    const pkg = JSON.parse(readFileSync(join(PANEL, "package.json"), "utf8")) as {
      dependencies?: Record<string, string>;
      devDependencies?: Record<string, string>;
    };
    expect(pkg.dependencies?.["lucide-react"]).toBeUndefined();
    expect(pkg.devDependencies?.["lucide-react"]).toBeUndefined();
    const offenders = sourceFiles(join(PANEL, "src")).filter(
      (file) => /\.(tsx?|css)$/.test(file) && readFileSync(file, "utf8").includes("lucide"),
    );
    expect(offenders).toEqual([]);
  });
});
