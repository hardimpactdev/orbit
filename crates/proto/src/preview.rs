//! The UI preview evidence of one checked delivery: which web views its pinned diff touches, and what a capture of the
//! running app showed.
//!
//! The node classifies the complete diff between the pinned base and the candidate once, beside the delivery check, and
//! answers a [`Preview`] on [`crate::instance_check::Checked`]. A [`Capture`], when one ran, travels beside it, so a
//! later check of the same delivery can bring one without reading the diff again. Its images stay in the node's own
//! out-bucket, and the Hub takes and verifies each before anything counts as seen.
//!
//! Nothing here carries free diagnostics. A capture that failed names one [`CaptureOutcome`] and each view one
//! [`CaptureAction`]. A view's route is the only free text, and [`CapturedView::label`] is the only form of it that may
//! leave the Hub's memory.

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::instance_check::Commit;

/// The most affected paths an answer lists. [`Preview::affected`] counts all of them.
pub const MAX_PATHS: usize = 50;
/// The most bytes of one listed path.
pub const MAX_PATH_BYTES: usize = 256;
/// The most views one capture may show.
pub const MAX_VIEWS: usize = 12;
/// The most parts of a route that a label shows.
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
    /// The classification of the complete diff `base`..`commit`, which changed `paths`.
    pub fn of<'a>(
        base: &Commit,
        commit: &Commit,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut affected = 0_u32;
        let mut shown = Vec::new();
        for path in paths.into_iter().filter(|path| is_web_view(path)) {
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
    /// The route or name of the view, such as `/settings`, as the capture used it. It can hold a credential: show
    /// [`CapturedView::label`] instead.
    pub view: String,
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

/// What stands for a part of a route that [`CapturedView::label`] does not show.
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
/// Words of ordinary routes, beside those of the changed files.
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

impl CapturedView {
    /// The view as it may be stored and shown: its route without origin, query and fragment, in which every part that is
    /// not made of known words reads [`HIDDEN`]. `paths` are the changed files, whose names are words of this repository
    /// and no secret of its visitors.
    pub fn label(&self, paths: &[String]) -> String {
        let mut known: std::collections::HashSet<String> = ROUTE_WORDS
            .iter()
            .chain(&SENSITIVE)
            .map(|word| (*word).to_owned())
            .collect();
        known.extend(paths.iter().flat_map(|path| words(path)));
        let route = match self.view.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
            None => &self.view,
        };
        let route = route.split(['?', '#']).next().unwrap_or_default().trim();
        let mut after_sensitive = false;
        let mut shown = Vec::new();
        for part in route.split('/').filter(|part| !part.trim().is_empty()) {
            let stem = part.trim().trim_end_matches(".html");
            let words = words(stem);
            let safe = !words.is_empty()
                && words.len() <= if after_sensitive { 1 } else { 4 }
                && words.iter().all(|word| known.contains(word));
            after_sensitive |= words.iter().any(|word| SENSITIVE.contains(&word.as_str()));
            shown.push(if safe {
                words.join("-")
            } else {
                HIDDEN.to_owned()
            });
            if shown.len() == MAX_PARTS {
                break;
            }
        }
        let lead = if route.starts_with('/') || shown.is_empty() {
            "/"
        } else {
            ""
        };
        format!("{lead}{}", shown.join("/"))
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

/// Folders whose files no web view renders: tests, documentation, fixtures and vendored code.
const IGNORED: [&str; 14] = [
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
    "vendor",
    ".github",
];
/// Folders that hold documentation, unless they lie inside a [`WEB_ROOTS`] folder.
const DOCS: [&str; 2] = ["docs", "doc"];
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
/// Folders whose plain modules a server or another package runs, never a page.
const SERVERS: [&str; 3] = ["server", "contracts", "migrations"];
/// Folders that hold browser modules as well as command line tools. The name of the file tells them apart.
const MIXED: [&str; 3] = ["scripts", "tools", "bin"];
/// First words of a command line tool's name in a [`MIXED`] folder.
const TOOL_NAMES: [&str; 19] = [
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
/// Parts of this repository whose modules no page loads.
const HEADLESS: [&str; 2] = ["conn/apps/server/", "contracts/"];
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

/// Whether a web view or panel renders the changed file `path`, relative to the repository root.
///
/// It errs towards yes: a file it cannot place keeps a delivery unverified, while a wrong no would claim that the change
/// has no UI at all.
fn is_web_view(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut folders: Vec<&str> = lower.split('/').collect();
    let Some(name) = folders.pop() else {
        return false;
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
        return false;
    }
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    if matches!(extension, "md" | "mdx") {
        return false;
    }
    // Everything a Conn panel ships reaches its page, its manifest and dependencies included.
    if lower.starts_with(PANELS) {
        return true;
    }
    if NATIVE.iter().any(|root| lower.starts_with(root))
        || folders
            .iter()
            .any(|f| f.ends_with(".xcassets") || f.ends_with(".xcodeproj"))
    {
        return false;
    }
    match extension {
        "jsx" | "tsx" | "vue" | "svelte" | "astro" | "css" | "scss" | "sass" | "less" | "pcss"
        | "styl" | "html" | "htm" | "twig" | "hbs" | "ejs" | "liquid" | "njk" | "webmanifest" => {
            true
        }
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => {
            let first = name.split(['-', '_', '.']).next().unwrap_or_default();
            let before_web = |folder: usize| web_root.is_none_or(|web| folder < web);
            !name.ends_with(".d.ts")
                && !HEADLESS.iter().any(|root| lower.starts_with(root))
                && !folders.iter().position(|f| SERVERS.contains(f)).is_some_and(before_web)
                // A web root below such a folder is a frontend of its own, such as `tools/starter/src`.
                && !(TOOL_NAMES.contains(&first)
                    && folders.iter().rposition(|f| MIXED.contains(f)).is_some_and(|tool| {
                        folders.iter().rposition(|f| WEB_ROOTS.contains(f)).is_none_or(|web| web < tool)
                    }))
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn affected(paths: &[&str]) -> Vec<String> {
        let (base, head) = (Commit::parse(BASE).unwrap(), Commit::parse(HEAD).unwrap());
        let found = Preview::of(&base, &head, paths.iter().copied());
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
            "scripts/release.ts",
            "scripts/build-icons.mjs",
            "tools/codegen.js",
            "server/src/index.ts",
            "conn/apps/server/tools/bench/startup.mjs",
            "conn/apps/server/crates/conn-preview/src/injected.js",
            "scripts/menu.test.js",
            "helpers/README.md",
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
    fn a_label_names_the_view_and_never_a_credential_of_its_route() {
        let label = |view: &str| {
            let view = CapturedView {
                view: view.into(),
                action: CaptureAction::Open,
                image: None,
            };
            view.label(&["resources/js/Pages/OrderSummary.vue".into()])
        };
        for (view, shown) in [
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
            (
                "/projects/7f3a9c/order-summary",
                "/projects/:value/order-summary",
            ),
            ("/orders/index.html", "/orders/index"),
            ("Nodes panel", "nodes-panel"),
            ("", "/"),
        ] {
            assert_eq!(label(view), shown, "{view}");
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
        let found = Preview::of(&base, &head, paths.iter().map(String::as_str));
        assert_eq!((found.affected, found.paths.len()), (80, MAX_PATHS));
        assert!(found.paths.iter().all(|path| path.len() <= MAX_PATH_BYTES));
    }
}
