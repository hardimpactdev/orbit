//! Whether a JavaScript or TypeScript module runs on the command line or in a page.
//!
//! A folder such as `scripts` holds both, and neither the name nor a word in the text tells them apart: `process` can be a
//! parameter, and `import type` leaves nothing behind. So the module is parsed and its names are resolved. What counts is
//! what is left once types are gone: the modules it loads, the globals it uses that nothing in it declares, and whether it
//! offers anything to an importer.
//!
//! It answers "tool" only on evidence. A module that shows none, does not parse or is too large counts as a page's: a
//! wrong "tool" would claim that a change has no UI.

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{Argument, Expression, ImportDeclarationSpecifier, Statement, StringLiteral},
};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::SourceType;

/// The largest module worth parsing.
const MAX_BYTES: usize = 64 * 1024;
/// The parser descends once per nested expression, at most one per byte. This holds the deepest module of [`MAX_BYTES`],
/// and only the part that is used takes memory.
const STACK: usize = 1024 * 1024 * 1024;

/// Modules only a command line runtime or a server has. Those that browser bundles also provide, such as `path`, count
/// under their `node:` name alone.
const RUNTIME: [&str; 11] = [
    "bun",
    "child_process",
    "cluster",
    "fs",
    "http",
    "http2",
    "https",
    "net",
    "os",
    "readline",
    "worker_threads",
];
/// Packages that drive a browser from outside. Code that uses the page inside them is still a tool's.
const AUTOMATION: [&str; 7] = [
    "@playwright/test",
    "happy-dom",
    "jsdom",
    "linkedom",
    "playwright",
    "playwright-core",
    "puppeteer",
];
/// Packages of the command line: argument parsers, process runners, compilers and bundlers.
const COMMAND: [&str; 34] = [
    "@changesets/cli",
    "@clack/prompts",
    "cac",
    "chokidar",
    "citty",
    "commander",
    "cross-spawn",
    "esbuild",
    "eslint",
    "execa",
    "fast-glob",
    "fs-extra",
    "glob",
    "globby",
    "inquirer",
    "meow",
    "minimist",
    "ora",
    "prettier",
    "prompts",
    "rimraf",
    "rolldown",
    "rollup",
    "semantic-release",
    "sharp",
    "shelljs",
    "svgo",
    "terser",
    "tinyexec",
    "tsup",
    "vite",
    "webpack",
    "yargs",
    "zx",
];
/// What a page's own globals are called. `HTML…Element` and `SVG…Element` count too.
const PAGE: [&str; 22] = [
    "$",
    "DOMParser",
    "IntersectionObserver",
    "MutationObserver",
    "ResizeObserver",
    "alert",
    "cancelAnimationFrame",
    "customElements",
    "document",
    "getComputedStyle",
    "getSelection",
    "history",
    "jQuery",
    "localStorage",
    "location",
    "matchMedia",
    "navigator",
    "requestAnimationFrame",
    "screen",
    "sessionStorage",
    "visualViewport",
    "window",
];
/// Members of the runtime's own `process` that a bundler gives no page.
const PROCESS: [&str; 10] = [
    "argv", "chdir", "cwd", "exit", "exitCode", "kill", "on", "stderr", "stdin", "stdout",
];
/// Members of `import.meta` that only a runtime sets.
const META: [&str; 5] = ["dir", "dirname", "filename", "main", "path"];
/// First words of a command's name. They count only for a module that offers nothing and loads packages alone.
const COMMANDS: [&str; 19] = [
    "bench",
    "benchmark",
    "build",
    "bundle",
    "ci",
    "codegen",
    "deploy",
    "gen",
    "generate",
    "lint",
    "migrate",
    "postbuild",
    "postinstall",
    "prebuild",
    "preinstall",
    "publish",
    "release",
    "seed",
    "typecheck",
];

/// Whether the module `text` at `path` is a command line tool or a server.
pub fn is_tool(path: &str, text: &str) -> bool {
    if text.len() > MAX_BYTES {
        return false;
    }
    // A failure of the parser stays in its thread and proves nothing.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || parsed(path, text).unwrap_or(false))
            .is_ok_and(|parser| parser.join().unwrap_or(false))
    })
}

fn parsed(path: &str, text: &str) -> Option<bool> {
    let name = path.rsplit('/').next()?;
    let source = SourceType::from_path(name).ok()?;
    let allocator = Allocator::default();
    let read = Parser::new(&allocator, text, source).parse();
    if read.fatal_error {
        return None;
    }
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&read.program);
    let mut evidence = Evidence::default();
    evidence.statements(&read.program.body, &built.semantic, source.is_typescript());
    evidence.expressions(&built.semantic);
    Some(evidence.tool(read.program.hashbang.is_some(), name))
}

/// What a module shows of where it runs.
#[derive(Debug, Default)]
struct Evidence {
    runtime: bool,
    automation: bool,
    page: bool,
    /// It loads a module of its own project.
    local: bool,
    package: bool,
    exports: bool,
}

impl Evidence {
    fn tool(&self, interpreter: bool, name: &str) -> bool {
        if interpreter || self.automation {
            return true;
        }
        if self.page {
            return false;
        }
        let command = name
            .split(['-', '_', '.'])
            .next()
            .is_some_and(|word| COMMANDS.contains(&word));
        // Nobody can import anything from it, and it runs nothing of its project: a page would have no use for it.
        self.runtime || (command && self.package && !self.local && !self.exports)
    }

    /// The module loads `source`, for more than its types.
    fn loads(&mut self, source: &StringLiteral<'_>) {
        // A name with half a surrogate pair names nothing.
        let Some(source) = source.value.as_str() else {
            return;
        };
        let mut parts = source.split('/');
        let package = match (parts.next(), parts.next()) {
            (Some(scope), Some(name)) if scope.starts_with('@') && scope.len() > 1 => {
                format!("{scope}/{name}")
            }
            (Some(name), _) => name.to_owned(),
            (None, _) => return,
        };
        if source.starts_with("node:") || source.starts_with("bun:") {
            self.runtime = true;
        } else if source.starts_with(['.', '/', '~', '#']) || source.starts_with("@/") {
            self.local = true;
        } else {
            self.package = true;
            self.runtime |=
                RUNTIME.contains(&package.as_str()) || COMMAND.contains(&package.as_str());
            self.automation |= AUTOMATION.contains(&package.as_str());
        }
    }

    fn statements(&mut self, body: &[Statement<'_>], semantic: &Semantic<'_>, types: bool) {
        for statement in body {
            match statement {
                Statement::ImportDeclaration(import) => {
                    let kept = match &import.specifiers {
                        _ if import.import_kind.is_type() => false,
                        // For its effects.
                        None => true,
                        Some(names) => names.iter().any(|name| {
                            let (local, only_type) = match name {
                                ImportDeclarationSpecifier::ImportSpecifier(name) => {
                                    (&name.local, name.import_kind.is_type())
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(name) => {
                                    (&name.local, false)
                                }
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(name) => {
                                    (&name.local, false)
                                }
                            };
                            // TypeScript also drops a name that is only used as a type.
                            !only_type
                                && (!types
                                    || local.symbol_id.get().is_none_or(|symbol| {
                                        let mut uses =
                                            semantic.scoping().get_resolved_references(symbol);
                                        uses.any(|name| name.is_value())
                                    }))
                        }),
                    };
                    if kept {
                        self.loads(&import.source);
                    }
                }
                Statement::ExportFromDeclaration(export) if !export.export_kind.is_type() => {
                    self.exports = true;
                    self.loads(&export.source);
                }
                Statement::ExportAllDeclaration(export) if !export.export_kind.is_type() => {
                    self.exports = true;
                    self.loads(&export.source);
                }
                Statement::ExportDefaultDeclaration(_)
                | Statement::ExportDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::TSExportAssignment(_) => self.exports = true,
                _ => {}
            }
        }
    }

    fn expressions(&mut self, semantic: &Semantic<'_>) {
        let nodes = semantic.nodes();
        // Names that nothing in the module declares, used as values.
        for (name, uses) in semantic.scoping().root_unresolved_references() {
            let name = name.as_str();
            let element =
                (name.starts_with("HTML") || name.starts_with("SVG")) && name.ends_with("Element");
            for id in uses {
                let used = semantic.scoping().get_reference(*id);
                if !used.is_value() {
                    continue;
                }
                let around = nodes.parent_kind(used.node_id());
                match name {
                    "Bun" | "Deno" | "__dirname" | "__filename" => self.runtime = true,
                    "module" | "exports" => self.exports = true,
                    "process" => {
                        self.runtime |= matches!(around, AstKind::StaticMemberExpression(member)
                            if PROCESS.contains(&member.property.name.as_str()));
                    }
                    "require" => {
                        if let AstKind::CallExpression(call) = around
                            && let Some(Argument::StringLiteral(source)) = call.arguments.first()
                        {
                            self.loads(source);
                        }
                    }
                    _ => self.page |= element || PAGE.contains(&name),
                }
            }
        }
        for node in nodes.iter() {
            match node.kind() {
                AstKind::ImportExpression(import) => {
                    if let Expression::StringLiteral(source) = &import.source {
                        self.loads(source);
                    }
                }
                AstKind::StaticMemberExpression(member) => {
                    self.runtime |= matches!(&member.object, Expression::ImportMeta(_))
                        && META.contains(&member.property.name.as_str());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_module_is_never_taken_for_a_tool() {
        for (path, text) in [
            // Names that only look like a runtime's.
            (
                "helpers/render.ts",
                "export function render(process: {exitCode: number}) { document.body.textContent = String(process.exitCode) }",
            ),
            (
                "helpers/exit.ts",
                "export const code = (process: {exit: number, stdout: string}) => process.stdout + process.exit",
            ),
            (
                "helpers/list.js",
                "const { process } = window.panel; export const out = () => process.stdout",
            ),
            (
                "helpers/fs.js",
                "const fs = require => require('fs'); export default fs",
            ),
            // Types leave nothing behind, marked or not.
            (
                "helpers/file.ts",
                "import type { Stats } from 'node:fs'; export const size = (file: Stats) => `${file.size} B`",
            ),
            (
                "helpers/file.ts",
                "import { type Stats } from 'node:fs'; export const size = (file: Stats) => file.size",
            ),
            (
                "helpers/file.ts",
                "import { Stats } from 'node:fs'; export const size = (file: Stats) => file.size",
            ),
            (
                "helpers/file.ts",
                "export type { Stats } from 'node:fs'; export const unit = 'B'",
            ),
            // Text is no code.
            (
                "scripts/help.js",
                "// #!/usr/bin/env node\nexport const help = \"import fs from 'node:fs'; process.exit(1)\"",
            ),
            // A command's name on a browser module.
            ("scripts/release-notes.js", "export const notes = []"),
            ("scripts/build-status.js", "const status = []"),
            (
                "scripts/generate.js",
                "import { start } from './start.js'; start()",
            ),
            (
                "scripts/deploy.js",
                "import confetti from 'canvas-confetti'; document.onclick = () => confetti()",
            ),
            (
                "scripts/menu.js",
                "$('.menu').on('click', () => process.env.NODE_ENV)",
            ),
            (
                "scripts/shared.js",
                "if (typeof window !== 'undefined') boot(); else import('node:fs')",
            ),
            ("scripts/broken.js", "import fs from 'node:fs'; const = ("),
            (
                "tools/slider.mjs",
                "import Swiper from 'swiper'; new Swiper('.slides')",
            ),
            ("tools/empty.js", ""),
        ] {
            assert!(!is_tool(path, text), "{path}: {text}");
        }
        let large = format!("import 'node:fs';{}", " ".repeat(MAX_BYTES));
        assert!(!is_tool("scripts/large.js", &large));
    }

    #[test]
    fn a_command_line_module_is_a_tool() {
        for (path, text) in [
            (
                "scripts/release.ts",
                "import { execa } from 'execa'\nawait execa('npm', ['publish'])",
            ),
            (
                "scripts/build-icons.mjs",
                "import { icons } from '@acme/icons'; await icons.write('dist')",
            ),
            (
                "tools/codegen.js",
                "const { generate } = require('@acme/schema'); generate()",
            ),
            ("scripts/create.ts", "#!/usr/bin/env bun\nconsole.log('hi')"),
            (
                "tools/server.mjs",
                "import { createServer } from 'node:http'; createServer().listen(1)",
            ),
            (
                "scripts/tag.js",
                "const [, , tag] = process.argv; console.log(tag)",
            ),
            (
                "scripts/pack.cjs",
                "const fs = require('fs'); module.exports = fs",
            ),
            (
                "scripts/run.ts",
                "if (import.meta.main) await Bun.write('a', 'b')",
            ),
            (
                "helpers/read.ts",
                "import { readFile, type Stats } from 'node:fs/promises'; export const read = readFile",
            ),
            ("helpers/fs.ts", "export * from 'fs/promises'"),
            // It looks at a page from outside.
            (
                "scripts/shots.js",
                "import { chromium } from 'playwright'; page.evaluate(() => document.title)",
            ),
        ] {
            assert!(is_tool(path, text), "{path}: {text}");
        }
    }

    /// The text comes from a task's branch. Whatever it nests, it ends as an answer and not the agent.
    #[test]
    fn hostile_nesting_ends_in_an_answer() {
        for part in [
            "(", "[", "{", "!", "- ", "x=>", "if(a)", "a?", "a=", "new ", "`${", "f(", "[{a:",
            "class{a=", "<a>",
        ] {
            let text = part.repeat(MAX_BYTES / part.len());
            is_tool("scripts/deep.ts", &text);
        }
        let closed = MAX_BYTES / 2;
        assert!(!is_tool(
            "scripts/deep.js",
            &format!("{}{}", "(".repeat(closed - 1), ")".repeat(closed - 1))
        ));
    }
}
