/**
 * A small diff-line highlighter for the Code tab. The design lab renders patches with
 * highlight.js and colors only `hljs-keyword`/`hljs-meta`, `hljs-string` and
 * `hljs-title`/`hljs-built_in`; this tokenizer approximates those three classes without a
 * highlighter dependency. Comments, literals and `this`/`self` stay in the plain code color, as in
 * the lab.
 */

export type HighlightKind = "keyword" | "string" | "title";

export interface HighlightToken {
  text: string;
  kind: HighlightKind | null;
}

const CODE_EXTENSIONS = new Set([
  "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "php", "swift", "rs", "go", "py", "rb",
  "java", "kt", "kts", "cs", "c", "h", "cc", "cpp", "hpp", "m", "mm", "vue", "svelte", "css",
  "scss", "less", "sh", "bash", "zsh", "yml", "yaml", "toml", "json", "sql", "scala", "dart",
  "lua", "ex", "exs",
]);

const HASH_COMMENT_EXTENSIONS = new Set([
  "py", "rb", "sh", "bash", "zsh", "yml", "yaml", "toml", "php", "ex", "exs",
]);

const KEYWORDS = new Set([
  "abstract", "and", "as", "async", "await", "break", "case", "catch", "class", "const",
  "continue", "crate", "def", "default", "defer", "deinit", "del", "delete", "do", "dyn", "echo",
  "elif", "else", "enum", "except", "export", "extends", "extension", "final", "finally", "fn",
  "for", "foreach", "from", "fun", "func", "function", "go", "guard", "if", "impl", "implements",
  "import", "in", "include", "init", "inout", "instanceof", "interface", "internal", "is",
  "lambda", "let", "loop", "match", "mod", "module", "move", "mut", "namespace", "new", "not",
  "of", "open", "or", "override", "package", "pass", "private", "protected", "protocol", "pub",
  "public", "raise", "readonly", "ref", "require", "return", "satisfies", "some", "static",
  "struct", "super", "switch", "throw", "throws", "trait", "try", "type", "typeof", "unsafe",
  "use", "val", "var", "void", "when", "where", "while", "with", "yield",
]);

const BUILT_INS = new Set([
  "any", "bigint", "bool", "boolean", "byte", "char", "double", "f32", "f64", "float", "i8",
  "i16", "i32", "i64", "i128", "int", "isize", "never", "number", "object", "str", "string",
  "symbol", "u8", "u16", "u32", "u64", "u128", "unknown", "usize", "console", "Math", "JSON",
  "Promise", "Array", "Object", "Map", "Set", "Date", "Error",
]);

export function highlightLanguage(path: string): string | null {
  const ext = path.split("/").pop()?.split(".").pop()?.toLowerCase() ?? "";
  return CODE_EXTENSIONS.has(ext) ? ext : null;
}

const TOKEN =
  /(\/\/.*$|\/\*.*?(?:\*\/|$))|(#.*$)|("(?:[^"\\]|\\.)*"?|'(?:[^'\\]|\\.)*'?|`(?:[^`\\]|\\.)*`?)|([A-Za-z_$][\w$]*)|(\s+|.)/g;

const DECLARATION_KEYWORDS = new Set(["def", "fn", "fun", "func", "function"]);

export function highlightLine(text: string, language: string | null): HighlightToken[] {
  if (!language || !text) return [{ text, kind: null }];
  const hashComments = HASH_COMMENT_EXTENSIONS.has(language);
  const tokens: HighlightToken[] = [];
  const push = (part: string, kind: HighlightKind | null) => {
    const last = tokens[tokens.length - 1];
    if (last && last.kind === kind) last.text += part;
    else tokens.push({ text: part, kind });
  };
  // highlight.js leaves parameter types plain and member names after `::` unhighlighted, so track
  // a declaration's parameter list and the previous two significant characters.
  let declaration: "none" | "keyword" | "name" = "none";
  let paramsDepth = 0;
  let prev = "";
  let prev2 = "";
  const remember = (part: string) => {
    if (!part.trim()) return;
    prev2 = part.length > 1 ? part.at(-2)! : prev.at(-1) ?? "";
    prev = part;
  };
  TOKEN.lastIndex = 0;
  for (let match = TOKEN.exec(text); match; match = TOKEN.exec(text)) {
    const [whole, comment, hash, str, ident] = match;
    if (comment !== undefined) {
      push(whole, null);
    } else if (hash !== undefined) {
      if (hashComments) {
        push(whole, null);
      } else {
        // Not a comment here (`#[derive]`, `#include`, CSS colors): tokenize after the `#`.
        push("#", null);
        TOKEN.lastIndex = match.index + 1;
        remember("#");
        continue;
      }
    } else if (str !== undefined) {
      push(whole, "string");
    } else if (ident !== undefined) {
      const next = text.slice(match.index + whole.length).match(/^\s*(\S)/)?.[1];
      const afterScope = prev.endsWith(":") && prev2 === ":";
      if (afterScope) push(whole, next === "(" ? "title" : null);
      else if (KEYWORDS.has(ident)) push(whole, "keyword");
      else if (next === "(" || BUILT_INS.has(ident)) push(whole, "title");
      else if (paramsDepth === 0 && /^[A-Z][a-z0-9]+[A-Za-z0-9]*$/.test(ident)) {
        push(whole, "title");
      } else push(whole, null);
      if (DECLARATION_KEYWORDS.has(ident)) declaration = "keyword";
      else if (declaration === "keyword") declaration = "name";
      else declaration = "none";
    } else {
      push(whole, null);
      if (whole === "(") {
        if (paramsDepth > 0) paramsDepth++;
        else if (declaration !== "none") paramsDepth = 1;
      } else if (whole === ")" && paramsDepth > 0) {
        paramsDepth--;
      }
      if (whole.trim()) declaration = "none";
    }
    remember(whole);
  }
  return tokens;
}
