//! The UI preview evidence of one checked delivery: which web views its pinned diff touches, and what a capture of the
//! running app showed.
//!
//! The node classifies the complete diff between the pinned base and the candidate once, beside the delivery check, and
//! answers a [`Preview`] on [`crate::instance_check::Checked`]. A [`Capture`], when one ran, travels beside it, so a
//! later check of the same delivery can bring one without reading the diff again. Its images stay in the node's own
//! out-bucket, and the Hub takes and verifies each before anything counts as seen.
//!
//! Nothing here carries free diagnostics. A capture that failed names one [`CaptureOutcome`], each view one
//! [`CaptureAction`] and its [`Route`], which drops every part that could be a credential as it is made. So the answer is
//! safe from its first byte on: in the agent's journal and receipt, and in all that the Hub makes of it.

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::instance_check::Commit;

/// The most affected paths an answer lists. [`Preview::affected`] counts all of them.
pub const MAX_PATHS: usize = 50;
/// The most bytes of one listed path.
pub const MAX_PATH_BYTES: usize = 256;
/// The most views one capture may show.
pub const MAX_VIEWS: usize = 12;
/// The most parts of a route that [`Route`] shows.
const MAX_PARTS: usize = 6;
/// The largest screenshot, which a model provider still accepts once encoded.
pub const MAX_IMAGE_BYTES: u64 = 3 * 1024 * 1024;

/// What the node found about the UI of one candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    /// The pinned commit the diff starts at.
    pub base: Commit,
    /// The candidate it ends at.
    pub commit: Commit,
    /// How many changed paths a web view renders. 0 means the change touches none.
    pub affected: u32,
    /// The first [`MAX_PATHS`] of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

impl Preview {
    /// The classification of the complete diff `base`..`commit`, which changed `paths`. `is_tool` tells of a path that
    /// [`ambiguous`] named whether its module runs on the command line.
    pub fn of<'a>(
        base: &Commit,
        commit: &Commit,
        paths: impl IntoIterator<Item = &'a str>,
        is_tool: impl Fn(&str) -> bool,
    ) -> Self {
        let mut affected = 0_u32;
        let mut shown = Vec::new();
        for path in paths.into_iter().filter(|path| match place(path) {
            Place::View => true,
            Place::Ambiguous => !is_tool(path),
            Place::Elsewhere => false,
        }) {
            affected = affected.saturating_add(1);
            if shown.len() < MAX_PATHS {
                let mut end = path.len().min(MAX_PATH_BYTES);
                while !path.is_char_boundary(end) {
                    end -= 1;
                }
                shown.push(path[..end].to_owned());
            }
        }
        Self {
            base: base.clone(),
            commit: commit.clone(),
            affected,
            paths: shown,
        }
    }
}

/// One capture of the running app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capture {
    /// The commit the captured app served.
    pub commit: Commit,
    pub outcome: CaptureOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<CapturedView>,
}

/// How a capture ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureOutcome {
    /// Every requested view was captured.
    Captured,
    /// A view did not load or its action failed.
    Failed,
    TimedOut,
    /// The task instance has no browser runtime.
    RuntimeMissing,
    /// The app, or a service it needs, did not run.
    ServiceUnavailable,
    /// An outcome this side does not know.
    #[serde(other)]
    Other,
}

/// One view of a capture, after its action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedView {
    pub view: Route,
    /// What was done there before the screenshot.
    pub action: CaptureAction,
    /// `None` when this view has no screenshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<CapturedImage>,
}

/// What a capture did in a view. A closed list, because a typed value or a followed link can hold a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureAction {
    Open,
    Click,
    Fill,
    Select,
    Submit,
    Scroll,
    Hover,
    /// An action this side does not know.
    #[serde(other)]
    Other,
}

impl CaptureAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open the view",
            Self::Click => "Click a control",
            Self::Fill => "Fill in a field",
            Self::Select => "Choose an option",
            Self::Submit => "Submit a form",
            Self::Scroll => "Scroll the view",
            Self::Hover => "Point at a control",
            Self::Other => "Another action",
        }
    }
}

/// What stands for a part of a route that [`Route`] does not show.
pub const HIDDEN: &str = ":value";

/// Parts of a route that a credential often follows. After one, only a single known word is shown.
const SENSITIVE: [&str; 20] = [
    "activate",
    "auth",
    "callback",
    "code",
    "confirm",
    "invitation",
    "invitations",
    "invite",
    "invites",
    "join",
    "key",
    "magic",
    "password",
    "reset",
    "secret",
    "share",
    "token",
    "unsubscribe",
    "verification",
    "verify",
];
/// Words of ordinary routes.
const ROUTE_WORDS: [&str; 72] = [
    "about",
    "account",
    "accounts",
    "activity",
    "add",
    "admin",
    "analytics",
    "api",
    "app",
    "billing",
    "blog",
    "board",
    "calendar",
    "cart",
    "categories",
    "category",
    "chat",
    "checkout",
    "contact",
    "create",
    "customers",
    "dashboard",
    "delete",
    "detail",
    "details",
    "docs",
    "edit",
    "email",
    "events",
    "files",
    "groups",
    "help",
    "history",
    "home",
    "inbox",
    "index",
    "invoice",
    "invoices",
    "list",
    "login",
    "logout",
    "members",
    "menu",
    "messages",
    "new",
    "nodes",
    "notifications",
    "order",
    "orders",
    "page",
    "pages",
    "panel",
    "panels",
    "payment",
    "plans",
    "posts",
    "preview",
    "pricing",
    "product",
    "products",
    "profile",
    "project",
    "projects",
    "register",
    "reports",
    "search",
    "security",
    "settings",
    "status",
    "tasks",
    "team",
    "users",
];

/// The lowercase words of a path part: split at punctuation and at each capital after a small letter.
fn words(part: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut small = false;
    for c in part.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && small) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words
                .last_mut()
                .expect("never empty")
                .extend(c.to_lowercase());
        }
        small = c.is_lowercase();
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Where a capture looked, such as `/settings`: its route without origin, query and fragment, in which every part that is
/// not made of the words of ordinary routes reads [`HIDDEN`]. An invitation or reset link holds its credential in the
/// path, and nothing tells it from a page's own name, so only known words are kept.
///
/// The route as it was never exists as this type, also not after reading one: making and reading both drop it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct Route(String);

impl Route {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Route> for String {
    fn from(route: Route) -> Self {
        route.0
    }
}

impl From<String> for Route {
    fn from(route: String) -> Self {
        Self::from(route.as_str())
    }
}

impl From<&str> for Route {
    fn from(raw: &str) -> Self {
        let known = |word: &String| {
            ROUTE_WORDS.contains(&word.as_str()) || SENSITIVE.contains(&word.as_str())
        };
        let route = match raw.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
            None => raw,
        };
        let route = route.split(['?', '#']).next().unwrap_or_default().trim();
        let mut after_sensitive = false;
        let mut shown = Vec::new();
        for part in route
            .split('/')
            .filter(|part| !part.trim().is_empty())
            .take(MAX_PARTS)
        {
            let words = words(part.trim().trim_end_matches(".html"));
            let safe = !words.is_empty()
                && words.len() <= if after_sensitive { 1 } else { 4 }
                && words.iter().all(known);
            after_sensitive |= words.iter().any(|word| SENSITIVE.contains(&word.as_str()));
            shown.push(if safe {
                words.join("-")
            } else {
                HIDDEN.to_owned()
            });
        }
        let lead = if route.starts_with('/') || shown.is_empty() {
            "/"
        } else {
            ""
        };
        Self(format!("{lead}{}", shown.join("/")))
    }
}

/// A PNG in the node's out-bucket, as the node that wrote it reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedImage {
    pub object: Uuid,
    pub bytes: u64,
    /// Lowercase hexadecimal.
    pub sha256: String,
}

/// A preview or capture that does not read as one is `None`, which means unknown, never a failure of the whole answer.
pub(crate) fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

/// Folders whose files no web view renders: tests, fixtures and installed packages.
const IGNORED: [&str; 13] = [
    "test",
    "tests",
    "__tests__",
    "__mocks__",
    "__snapshots__",
    "spec",
    "specs",
    "e2e",
    "proofs",
    "testdata",
    "fixtures",
    "node_modules",
    ".github",
];
/// Folders that hold documentation and vendored packages, unless they lie inside a [`WEB_ROOTS`] folder, as published
/// views and assets do.
const DOCS: [&str; 3] = ["docs", "doc", "vendor"];
/// Folders a web frontend is built or served from.
const WEB_ROOTS: [&str; 10] = [
    "src",
    "app",
    "resources",
    "public",
    "static",
    "pages",
    "components",
    "views",
    "templates",
    "panel",
];
/// Folders whose plain modules a server runs, never a page.
const SERVERS: [&str; 2] = ["server", "migrations"];
/// Folders that hold browser modules as well as command line tools. Only the module itself tells them apart.
const MIXED: [&str; 4] = ["scripts", "tools", "bin", "helpers"];
/// Parts of this repository whose modules no page loads.
const HEADLESS: [&str; 2] = ["conn/apps/server/", "contracts/typescript/"];
/// What only a module of the command line or a server has, as a POSIX extended expression for `git grep`: an interpreter
/// line, a runtime's own modules, or its process. Modules that browser bundles also provide, such as `path`, count only
/// under their `node:` name.
pub const TOOLING: &str = r#"^#!|(from|import|require\()[[:space:]]*["'](node:|bun:|bun["']|(child_process|fs|fs/promises|http|https|net|os|readline|worker_threads)["'])|(^|[^[:alnum:]_.])(process\.(argv|exit|exitCode|cwd|stdin|stdout|stderr)|Bun\.|Deno\.)|import\.meta\.(main|dir)"#;
/// The most modules worth a look. A larger change counts them all as views.
pub const MAX_AMBIGUOUS: usize = 200;
/// Conn's web panels. The rest of its Mac app is native.
const PANELS: &str = "conn/apps/gpui/panels/";
/// Native apps of this repository.
const NATIVE: [&str; 5] = [
    "conn/apps/gpui/",
    "conn/apps/ios/",
    "apps/macos/",
    "apps/ios/",
    "apps/android/",
];

/// The paths whose name does not tell whether a page loads them: plain modules in a folder that also holds command line
/// tools. Empty for a change without any, which then needs no look at a file.
pub fn ambiguous(paths: &[String]) -> Vec<&str> {
    let paths = paths.iter().map(String::as_str);
    paths
        .filter(|path| place(path) == Place::Ambiguous)
        .collect()
}

/// Where a changed file ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A web view or panel renders it.
    View,
    /// A page or the command line: see [`ambiguous`].
    Ambiguous,
    Elsewhere,
}

/// Places the changed file `path`, relative to the repository root.
///
/// It errs towards a view: a file it cannot place keeps a delivery unverified, while a wrong no would claim that the change
/// has no UI at all.
fn place(path: &str) -> Place {
    let lower = path.to_ascii_lowercase();
    let mut folders: Vec<&str> = lower.split('/').collect();
    let Some(name) = folders.pop() else {
        return Place::Elsewhere;
    };
    let is_docs = |folder: &&str| DOCS.contains(folder);
    let web_root = folders.iter().position(|f| WEB_ROOTS.contains(f));
    if folders.iter().any(|f| IGNORED.contains(f))
        || folders
            .iter()
            .position(is_docs)
            .is_some_and(|docs| web_root.is_none_or(|web| docs < web))
        || [".test.", ".spec.", ".stories."]
            .iter()
            .any(|part| name.contains(part))
    {
        return Place::Elsewhere;
    }
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    if matches!(extension, "md" | "mdx") {
        return Place::Elsewhere;
    }
    // Everything a Conn panel ships reaches its page, its manifest and dependencies included.
    if lower.starts_with(PANELS) {
        return Place::View;
    }
    if NATIVE.iter().any(|root| lower.starts_with(root))
        || folders
            .iter()
            .any(|f| f.ends_with(".xcassets") || f.ends_with(".xcodeproj"))
    {
        return Place::Elsewhere;
    }
    let view = match extension {
        "jsx" | "tsx" | "vue" | "svelte" | "astro" | "css" | "scss" | "sass" | "less" | "pcss"
        | "styl" | "html" | "htm" | "twig" | "hbs" | "ejs" | "liquid" | "njk" | "webmanifest" => {
            true
        }
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => {
            let served = |folder: usize| web_root.is_none_or(|web| folder < web);
            if name.ends_with(".d.ts")
                || HEADLESS.iter().any(|root| lower.starts_with(root))
                || folders
                    .iter()
                    .position(|f| SERVERS.contains(f))
                    .is_some_and(served)
            {
                return Place::Elsewhere;
            }
            if folders.iter().any(|f| MIXED.contains(f)) {
                return Place::Ambiguous;
            }
            true
        }
        "svg" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "ico" | "woff" | "woff2"
        | "ttf" | "otf" | "webm" | "mp4" => {
            // A Rust crate's own images are its native app's.
            !folders.contains(&"crates")
        }
        "php" => {
            name.ends_with(".blade.php")
                || folders.windows(2).any(|pair| {
                    matches!(
                        pair,
                        ["resources", "views"]
                            | ["app", "livewire" | "filament"]
                            | ["view", "components"]
                    )
                })
        }
        "json" => name == "panel.json" || name.ends_with("-panel.json") || name == "manifest.json",
        _ => folders
            .windows(2)
            .any(|pair| pair == ["resources", "views"]),
    };
    if view { Place::View } else { Place::Elsewhere }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn affected(paths: &[&str]) -> Vec<String> {
        let (base, head) = (Commit::parse(BASE).unwrap(), Commit::parse(HEAD).unwrap());
        let found = Preview::of(&base, &head, paths.iter().copied(), |path| {
            path.contains("cli")
        });
        assert_eq!(found.affected as usize, found.paths.len());
        assert_eq!((found.base, found.commit), (base, head));
        found.paths
    }

    #[test]
    fn preview_paths_for_revision_match_web_views_panels_and_nothing_else() {
        for path in [
            // Web frontend roots, assets and templates.
            "resources/js/Pages/Dashboard.vue",
            "resources/views/docs/index.blade.php",
            "app/Livewire/Counter.php",
            "public/logo.svg",
            "public/vendor/editor/editor.js",
            "resources/views/vendor/mail/button.blade.php",
            "crates/hub/templates/login.html",
            "apps/web/src/index.ts",
            // Conn's own panels, their manifests and dependencies included.
            "conn/apps/gpui/panels/api/src/App.tsx",
            "conn/apps/gpui/panels/api/conn-panel.json",
            "conn/apps/gpui/panels/api/bun.lock",
            "conn/apps/gpui/panels/nodes-relay/panel/session.mjs",
            // A standalone panel, such as Mission Control, from its own repository root.
            "orbit-panel.json",
            "index.html",
            "src/App.tsx",
            "src/lib/tasks.ts",
            "src/theme.css",
            "Main.svelte",
            "assets/icon.png",
            // Its browser modules can live in any folder, also one that elsewhere holds tools.
            "scripts/menu.js",
            "helpers/render.ts",
            "tools/zoom.mjs",
            "conn/tools/panel-starter/src/notes.ts",
        ] {
            assert_eq!(affected(&[path]), [path]);
        }
        for path in [
            "crates/ext-tasks/src/workflow.rs",
            "Cargo.lock",
            "docs/api/task/show.mdx",
            "docs/flows-data/task.js",
            "README.md",
            "src/App.test.tsx",
            "tests/panel.ts",
            "conn/apps/gpui/panels/nodes-relay/tests/session.test.mjs",
            "conn/apps/gpui/panels/mcp/README.md",
            "conn/apps/gpui/crates/conn-assets/assets/icons/files/rust.svg",
            "conn/apps/ios/ConnCore/App.swift",
            "apps/macos/Resources/icon.png",
            "proofs/task/lifecycle.test.ts",
            "conn/apps/server/helpers/sdk-host/host.mjs",
            "contracts/typescript/src/index.ts",
            "scripts/cli.ts",
            "conn/tools/panel-starter/scripts/cli/create.ts",
            "server/src/index.ts",
            "conn/apps/server/tools/bench/startup.mjs",
            "conn/apps/server/crates/conn-preview/src/injected.js",
            "scripts/menu.test.js",
            "helpers/README.md",
            "vendor/acme/ui/resources/app.css",
            "app/Models/User.php",
            ".github/workflows/ci.yml",
        ] {
            assert!(affected(&[path]).is_empty(), "{path}");
        }
        // One web file among many makes the whole delivery eligible.
        assert_eq!(
            affected(&["src/main.rs", "docs/a.md", "web/app.css"]),
            ["web/app.css"]
        );
        assert!(affected(&[]).is_empty());
    }

    #[test]
    fn only_a_module_among_tools_needs_a_look() {
        let paths = [
            "src/main.rs",
            "src/App.tsx",
            "src/helpers/format.ts",
            "tools/view.css",
            "scripts/menu.js",
            "scripts/menu.test.js",
            "server/scripts/start.mjs",
        ]
        .map(str::to_owned);
        assert_eq!(
            ambiguous(&paths),
            ["src/helpers/format.ts", "scripts/menu.js"]
        );
        assert!(ambiguous(&["src/lib.rs".into(), "docs/a.md".into()]).is_empty());
    }

    #[test]
    fn a_route_names_the_view_and_never_holds_a_credential() {
        for (raw, shown) in [
            (
                "https://example.test/invite/synthetic-invite-code",
                "/invite/:value",
            ),
            (
                "/password/reset/synthetic-token?email=a@b.test",
                "/password/reset/:value",
            ),
            ("/reset-password/abcdef", "/reset-password/:value"),
            // Known words after such a part can still be a passphrase.
            ("/join/orders-cart-home", "/join/:value"),
            ("/synthetic-short-link", "/:value"),
            ("https://user:synthetic@example.test", "/"),
            ("/settings/profile#synthetic", "/settings/profile"),
            ("/projects/7f3a9c/orders", "/projects/:value/orders"),
            ("/orders/index.html", "/orders/index"),
            ("Nodes panel", "nodes-panel"),
            ("", "/"),
        ] {
            // Made here, read from an answer, or read again: the raw route is gone each time.
            let made = Route::from(raw);
            assert_eq!(made.as_str(), shown, "{raw}");
            let read: Route = serde_json::from_value(serde_json::json!(raw)).unwrap();
            assert_eq!(
                (&read, serde_json::to_value(&read).unwrap()),
                (&made, serde_json::json!(shown))
            );
            assert_eq!(Route::from(shown), made);
        }
        let unknown = serde_json::from_str::<CaptureAction>("\"Type synthetic-token\"").unwrap();
        assert_eq!(unknown.label(), "Another action");
    }

    #[test]
    fn a_long_list_is_counted_whole_and_shown_in_part() {
        let paths: Vec<String> = (0..80)
            .map(|n| format!("src/{}{n}.css", "é".repeat(200)))
            .collect();
        let (base, head) = (Commit::parse(BASE).unwrap(), Commit::parse(HEAD).unwrap());
        let found = Preview::of(&base, &head, paths.iter().map(String::as_str), |_| false);
        assert_eq!((found.affected, found.paths.len()), (80, MAX_PATHS));
        assert!(found.paths.iter().all(|path| path.len() <= MAX_PATH_BYTES));
    }
}
