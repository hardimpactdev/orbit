//! `project.detect`: what a Project's source says about it (Orbit's `ComposerSourceClassifier` and
//! `InstancePhpVersionCatalog`, as `CaptureProjectSourceFactsAction` reads them): the PHP version its Instances run,
//! whether it is a Laravel application, or the code of the rule its source breaks. The files come from the
//! `project.source` action; this module only classifies.

use serde::Serialize;
use serde_json::{Map, Value};

use super::rules::ProjectType;

const PHP_UNSUPPORTED: &str = "app-dev.php_version_unsupported";

/// The PHP versions an Instance runs, newest first. Omega's runtime carries one static build (`pins::PHP_VERSION`).
pub const PHP_VERSIONS: [&str; 1] = [orbit_proto::DEV_PHP_VERSION];

/// The facts a source read records (Orbit's `php_version`, `is_laravel` and `source_profile_error`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Facts {
    pub php_version: Option<String>,
    pub laravel: bool,
    pub source_profile_error: Option<&'static str>,
}

/// How the type's framework entry point (`artisan`, or `bin/console` for a Symfony app) sits in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryPoint {
    /// A regular file (mode 100644 or 100755).
    Regular,
    Absent,
    /// A link, a submodule or anything else.
    Unsafe,
}

impl EntryPoint {
    /// From a `project.source` file answer: `{mode, ...}` or null.
    pub fn of(file: &Value) -> Self {
        match file["mode"].as_str() {
            None => Self::Absent,
            Some("100644" | "100755") => Self::Regular,
            Some(_) => Self::Unsafe,
        }
    }
}

/// The entry point of the type's framework, as Orbit's `ProjectType::frameworkEntryPoint`.
pub fn entry_point(kind: ProjectType) -> &'static str {
    if kind == ProjectType::SymfonyApp {
        "bin/console"
    } else {
        "artisan"
    }
}

/// The application folder of a root (Orbit's `ApplicationDirectory`): a web root's parent when it ends in `public`,
/// else the root itself; `.` is the repository's root.
pub fn application_dir(root: Option<&str>) -> String {
    let root = root.unwrap_or(".").trim_matches('/');
    let dir = match root.rsplit_once('/') {
        Some((parent, "public")) => parent,
        None if root == "public" => "",
        _ => root,
    };
    if dir == "." {
        String::new()
    } else {
        dir.to_owned()
    }
}

/// The repository paths a source read takes for `kind` and `root`: `.env.example`, `composer.json` (a monorepo's at the
/// repository's root) and the entry point.
pub fn source_paths(kind: ProjectType, root: Option<&str>) -> SourcePaths {
    let app = application_dir(root);
    SourcePaths {
        template: at(&app, ".env.example"),
        composer: if kind == ProjectType::Monorepo {
            "composer.json".into()
        } else {
            at(&app, "composer.json")
        },
        entry: at(&app, entry_point(kind)),
    }
}

/// The paths of one source read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePaths {
    pub template: String,
    pub composer: String,
    pub entry: String,
}

impl SourcePaths {
    pub fn all(&self) -> Vec<String> {
        vec![
            self.template.clone(),
            self.composer.clone(),
            self.entry.clone(),
        ]
    }
}

/// The facts of a source read: no composer.json gives no PHP version and no error (a Project may have none).
pub fn facts(kind: ProjectType, paths: &SourcePaths, files: &Map<String, Value>) -> Facts {
    let none = Value::Null;
    let composer = files.get(&paths.composer).unwrap_or(&none);
    if composer.is_null() {
        return Facts {
            php_version: None,
            laravel: false,
            source_profile_error: None,
        };
    }
    let entry = EntryPoint::of(files.get(&paths.entry).unwrap_or(&none));
    let classified = composer["content"]
        .as_str()
        .filter(|_| EntryPoint::of(composer) == EntryPoint::Regular)
        .ok_or(PHP_UNSUPPORTED)
        .and_then(|json| classify(json, kind, entry));
    match classified {
        Ok((php, laravel)) => Facts {
            php_version: Some(php.to_owned()),
            laravel,
            source_profile_error: None,
        },
        Err(code) => Facts {
            php_version: None,
            laravel: false,
            source_profile_error: Some(code),
        },
    }
}

/// Orbit's `ComposerSourceClassifier::classify`: the PHP version and whether the source is a Laravel application, or
/// the error code of the rule it breaks.
pub fn classify(
    json: &str,
    kind: ProjectType,
    entry: EntryPoint,
) -> Result<(&'static str, bool), &'static str> {
    const LARAVEL: &str = "app-dev.laravel_source_invalid";
    const SYMFONY: &str = "app-dev.symfony_source_invalid";
    let composer: Value = serde_json::from_str(json).map_err(|_| PHP_UNSUPPORTED)?;
    // PHP's json_decode gives an array for an object or a list; anything else is refused.
    if !composer.is_object() && !composer.is_array() {
        return Err(PHP_UNSUPPORTED);
    }
    let empty = Map::new();
    let require = composer["require"].as_object().unwrap_or(&empty);
    let require_dev = composer["require-dev"].as_object().unwrap_or(&empty);
    let constraint = match require.get("php") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) => Some(c.as_str()),
        Some(_) => return Err(PHP_UNSUPPORTED),
    };
    let version = select_php(constraint).ok_or(PHP_UNSUPPORTED)?;
    match kind {
        ProjectType::Monorepo => return Ok((version, false)),
        ProjectType::SymfonyApp => {
            let symfony = require.get("symfony/framework-bundle");
            if entry == EntryPoint::Unsafe || (entry == EntryPoint::Regular) != symfony.is_some() {
                return Err(SYMFONY);
            }
            if symfony.is_some_and(|v| !v.is_string()) {
                return Err(SYMFONY);
            }
            return Ok((version, false));
        }
        _ => {}
    }
    let declarations: Vec<&Value> = [
        require.get("laravel/framework"),
        require_dev.get("laravel/framework"),
    ]
    .into_iter()
    .flatten()
    .filter(|v| !v.is_null())
    .collect();
    if kind != ProjectType::LaravelPackage
        && (entry == EntryPoint::Unsafe
            || (entry == EntryPoint::Regular) != (declarations.len() == 1))
    {
        return Err(LARAVEL);
    }
    if declarations.first().is_some_and(|v| !v.is_string()) {
        return Err(LARAVEL);
    }
    Ok((
        version,
        kind != ProjectType::LaravelPackage && entry == EntryPoint::Regular,
    ))
}

/// Orbit's `InstancePhpVersionCatalog::select`: the newest version whose `X.Y.0` the Composer constraint allows; no
/// constraint takes the newest.
pub fn select_php(constraint: Option<&str>) -> Option<&'static str> {
    let Some(c) = constraint else {
        return Some(PHP_VERSIONS[0]);
    };
    let parsed = parse_constraint(c)?;
    PHP_VERSIONS.into_iter().find(|v| {
        let mut parts = v.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        let version = [parts.next().unwrap_or(0), parts.next().unwrap_or(0), 0, 0];
        parsed
            .iter()
            .any(|all| all.iter().all(|r| r.allows(version)))
    })
}

/// A version bound: `op` against a version of up to four numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bound {
    op: Op,
    version: [u64; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    Ne,
}

impl Bound {
    fn allows(&self, v: [u64; 4]) -> bool {
        let o = v.cmp(&self.version);
        match self.op {
            Op::Ge => o.is_ge(),
            Op::Gt => o.is_gt(),
            Op::Le => o.is_le(),
            Op::Lt => o.is_lt(),
            Op::Eq => o.is_eq(),
            Op::Ne => o.is_ne(),
        }
    }
}

/// The parts of a Composer constraint that a PHP version constraint uses: `||` (or `|`) between alternatives, a space or
/// a comma between bounds that must all hold, `^`, `~`, the comparison operators, `*`/`x` wildcards and `a - b` ranges;
/// a stability flag (`@dev`) or `v` prefix is dropped. Answers the alternatives, each a list of bounds, or none for a
/// constraint Composer would refuse.
fn parse_constraint(c: &str) -> Option<Vec<Vec<Bound>>> {
    if c.is_empty() || c.len() > 255 || c.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let mut alternatives = Vec::new();
    for alt in c.split("||").flat_map(|a| a.split('|')) {
        let alt = alt.trim();
        if alt.is_empty() {
            return None;
        }
        let mut bounds = Vec::new();
        let words: Vec<&str> = alt.split([' ', ',']).filter(|w| !w.is_empty()).collect();
        let mut i = 0;
        while i < words.len() {
            if i + 2 < words.len() && words[i + 1] == "-" {
                let (lo, _) = version(words[i])?;
                let (hi, hi_parts) = version(words[i + 2])?;
                bounds.push(Bound {
                    op: Op::Ge,
                    version: lo,
                });
                bounds.push(if hi_parts == 4 {
                    Bound {
                        op: Op::Le,
                        version: hi,
                    }
                } else {
                    Bound {
                        op: Op::Lt,
                        version: bump(hi, hi_parts - 1),
                    }
                });
                i += 3;
                continue;
            }
            // `>= 8.2`: an operator apart from its version.
            let word = if matches!(
                words[i],
                ">=" | "<=" | ">" | "<" | "=" | "==" | "!=" | "^" | "~"
            ) && i + 1 < words.len()
            {
                i += 1;
                format!("{}{}", words[i - 1], words[i])
            } else {
                words[i].to_owned()
            };
            bounds.extend(bounds_of(&word)?);
            i += 1;
        }
        alternatives.push(bounds);
    }
    Some(alternatives)
}

/// The bounds of one constraint word.
fn bounds_of(word: &str) -> Option<Vec<Bound>> {
    let word = word.split('@').next().unwrap_or_default();
    let (op, rest) = ["^", "~", ">=", "<=", "!=", "==", ">", "<", "="]
        .into_iter()
        .find_map(|op| word.strip_prefix(op).map(|r| (op, r)))
        .unwrap_or(("", word));
    if rest == "*" || rest.eq_ignore_ascii_case("x") {
        return op.is_empty().then(|| {
            vec![Bound {
                op: Op::Ge,
                version: [0; 4],
            }]
        });
    }
    // A wildcard version: `8.*`, `8.2.x`.
    let trimmed = rest
        .strip_suffix(".*")
        .or_else(|| rest.strip_suffix(".x"))
        .or_else(|| rest.strip_suffix(".X"));
    if let Some(prefix) = trimmed {
        if !op.is_empty() {
            return None;
        }
        let (lo, n) = version(prefix)?;
        return Some(vec![
            Bound {
                op: Op::Ge,
                version: lo,
            },
            Bound {
                op: Op::Lt,
                version: bump(lo, n - 1),
            },
        ]);
    }
    let (v, n) = version(rest)?;
    let ge = Bound {
        op: Op::Ge,
        version: v,
    };
    Some(match op {
        "^" => {
            // The first non-zero part stays; a bare `^0` keeps the major.
            let keep = v.iter().take(n).position(|p| *p != 0).unwrap_or(n - 1);
            vec![
                ge,
                Bound {
                    op: Op::Lt,
                    version: bump(v, keep),
                },
            ]
        }
        "~" => {
            let keep = if n == 1 { 0 } else { n - 2 };
            vec![
                ge,
                Bound {
                    op: Op::Lt,
                    version: bump(v, keep),
                },
            ]
        }
        ">=" => vec![ge],
        ">" => vec![Bound {
            op: Op::Gt,
            version: v,
        }],
        "<=" => vec![Bound {
            op: Op::Le,
            version: v,
        }],
        "<" => vec![Bound {
            op: Op::Lt,
            version: v,
        }],
        "!=" => vec![Bound {
            op: Op::Ne,
            version: v,
        }],
        // An exact version with fewer parts is a range: `8.2` allows every 8.2.x.
        _ if n < 4 => vec![
            ge,
            Bound {
                op: Op::Lt,
                version: bump(v, n - 1),
            },
        ],
        _ => vec![Bound {
            op: Op::Eq,
            version: v,
        }],
    })
}

/// A version of one to four numbers, `v` prefix allowed, and how many numbers it gave.
fn version(text: &str) -> Option<([u64; 4], usize)> {
    let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let text = text.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = text.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut v = [0u64; 4];
    for (slot, part) in v.iter_mut().zip(&parts) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    Some((v, parts.len()))
}

/// `v` with part `at` one higher and every later part zero.
fn bump(mut v: [u64; 4], at: usize) -> [u64; 4] {
    v[at] += 1;
    for p in v.iter_mut().skip(at + 1) {
        *p = 0;
    }
    v
}

/// A path inside the application folder `app`.
fn at(app: &str, file: &str) -> String {
    if app.is_empty() {
        file.to_owned()
    } else {
        format!("{app}/{file}")
    }
}

/// Every path one read takes: the facts' paths and the ones [`detected_type`] looks at.
pub fn read_paths(kind: ProjectType, root: Option<&str>) -> Vec<String> {
    let app = application_dir(root);
    let mut paths = source_paths(kind, root).all();
    for f in ["composer.json", "artisan", "bin/console", "package.json"] {
        let p = at(&app, f);
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

/// Which type the application folder `app` looks like: a Symfony entry point and bundle, a Laravel entry point and
/// framework, a package's Laravel requirement, or only a `package.json`. None when nothing tells.
pub fn detected_type(app: &str, files: &Map<String, Value>) -> Option<ProjectType> {
    let regular = |f: &str| files.get(&at(app, f)).map(EntryPoint::of) == Some(EntryPoint::Regular);
    let composer: Option<Value> = files
        .get(&at(app, "composer.json"))
        .filter(|f| EntryPoint::of(f) == EntryPoint::Regular)
        .and_then(|f| f["content"].as_str())
        .and_then(|c| serde_json::from_str(c).ok());
    let requires = |name: &str| {
        composer.as_ref().is_some_and(|c| {
            c["require"].get(name).is_some() || c["require-dev"].get(name).is_some()
        })
    };
    if regular("bin/console") && requires("symfony/framework-bundle") {
        return Some(ProjectType::SymfonyApp);
    }
    if regular("artisan") && requires("laravel/framework") {
        return Some(ProjectType::LaravelApp);
    }
    if requires("illuminate/support") || requires("laravel/framework") {
        return Some(ProjectType::LaravelPackage);
    }
    if regular("package.json") && composer.is_none() {
        return Some(ProjectType::NodePackage);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LARAVEL: &str = r#"{"require": {"php": "^8.2", "laravel/framework": "^12.0"}}"#;

    #[test]
    fn a_laravel_app_needs_its_artisan_and_one_framework_declaration() {
        assert_eq!(
            classify(LARAVEL, ProjectType::LaravelApp, EntryPoint::Regular),
            Ok(("8.5", true))
        );
        assert_eq!(
            classify(LARAVEL, ProjectType::LaravelApp, EntryPoint::Absent),
            Err("app-dev.laravel_source_invalid")
        );
        assert_eq!(
            classify(LARAVEL, ProjectType::LaravelApp, EntryPoint::Unsafe),
            Err("app-dev.laravel_source_invalid")
        );
        let none = r#"{"require": {"php": "^8.2"}}"#;
        assert_eq!(
            classify(none, ProjectType::LaravelApp, EntryPoint::Regular),
            Err("app-dev.laravel_source_invalid")
        );
        // Declared in both require and require-dev: two declarations.
        let both = r#"{"require": {"laravel/framework": "^12"}, "require-dev": {"laravel/framework": "^12"}}"#;
        assert_eq!(
            classify(both, ProjectType::LaravelApp, EntryPoint::Regular),
            Err("app-dev.laravel_source_invalid")
        );
        let not_text = r#"{"require": {"laravel/framework": 12}}"#;
        assert_eq!(
            classify(not_text, ProjectType::LaravelApp, EntryPoint::Regular),
            Err("app-dev.laravel_source_invalid")
        );
    }

    #[test]
    fn a_laravel_package_is_never_a_laravel_application() {
        assert_eq!(
            classify(LARAVEL, ProjectType::LaravelPackage, EntryPoint::Absent),
            Ok(("8.5", false))
        );
        assert_eq!(
            classify(LARAVEL, ProjectType::LaravelPackage, EntryPoint::Regular),
            Ok(("8.5", false))
        );
    }

    #[test]
    fn a_symfony_app_needs_its_console_and_its_bundle() {
        let symfony = r#"{"require": {"php": ">=8.2", "symfony/framework-bundle": "7.*"}}"#;
        assert_eq!(
            classify(symfony, ProjectType::SymfonyApp, EntryPoint::Regular),
            Ok(("8.5", false))
        );
        assert_eq!(
            classify(symfony, ProjectType::SymfonyApp, EntryPoint::Absent),
            Err("app-dev.symfony_source_invalid")
        );
        assert_eq!(
            classify(
                r#"{"require": {}}"#,
                ProjectType::SymfonyApp,
                EntryPoint::Absent
            ),
            Ok(("8.5", false))
        );
    }

    #[test]
    fn a_monorepo_takes_only_its_php_version() {
        assert_eq!(
            classify(r#"{}"#, ProjectType::Monorepo, EntryPoint::Absent),
            Ok(("8.5", false))
        );
    }

    #[test]
    fn a_bad_composer_file_or_php_constraint_is_unsupported() {
        for json in [
            "not json",
            "12",
            r#"{"require": {"php": 8}}"#,
            r#"{"require": {"php": "^7.4"}}"#,
        ] {
            assert_eq!(
                classify(json, ProjectType::Monorepo, EntryPoint::Absent),
                Err("app-dev.php_version_unsupported"),
                "{json}"
            );
        }
    }

    #[test]
    fn php_constraints_select_the_newest_allowed_version() {
        for ok in [
            "^8.2",
            "^8.1|^8.2",
            "^8.3 || ^8.4",
            ">=8.2",
            ">= 8.2",
            "~8.5.0",
            "8.5.*",
            "8.*",
            "*",
            ">=8.2 <9.0",
            ">=8.2,<9",
            "^8.2@dev",
            "8.0 - 8.5",
            "v8.5.0",
            "!=8.4",
        ] {
            assert_eq!(select_php(Some(ok)), Some("8.5"), "{ok}");
        }
        for no in [
            "^7.4", "~8.4.0", "8.4.*", "<8.5", "8.4", "^9", "", "abc", "^8.2 ||",
        ] {
            assert_eq!(select_php(Some(no)), None, "{no}");
        }
        assert_eq!(select_php(None), Some("8.5"));
    }

    #[test]
    fn application_folders_and_paths_follow_the_root() {
        assert_eq!(application_dir(Some("public")), "");
        assert_eq!(application_dir(Some(".")), "");
        assert_eq!(application_dir(Some("apps/web/public")), "apps/web");
        assert_eq!(application_dir(Some("server/web/public")), "server/web");
        assert_eq!(
            application_dir(Some("storybook-static")),
            "storybook-static"
        );
        let p = source_paths(ProjectType::Monorepo, Some("apps/web/public"));
        assert_eq!(p.composer, "composer.json");
        assert_eq!(p.entry, "apps/web/artisan");
        assert_eq!(p.template, "apps/web/.env.example");
        assert_eq!(
            source_paths(ProjectType::SymfonyApp, Some("public")).entry,
            "bin/console"
        );
    }

    #[test]
    fn facts_come_from_the_read_files() {
        let paths = source_paths(ProjectType::LaravelApp, Some("public"));
        let files = json!({
            "composer.json": {"mode": "100644", "content": LARAVEL},
            "artisan": {"mode": "100755", "content": "#!/usr/bin/env php"},
            ".env.example": null,
        });
        let f = facts(ProjectType::LaravelApp, &paths, files.as_object().unwrap());
        assert_eq!(
            f,
            Facts {
                php_version: Some("8.5".into()),
                laravel: true,
                source_profile_error: None
            }
        );
        let link = json!({"composer.json": {"mode": "100644", "content": LARAVEL}, "artisan": {"mode": "120000"}});
        let f = facts(ProjectType::LaravelApp, &paths, link.as_object().unwrap());
        assert_eq!(
            f.source_profile_error,
            Some("app-dev.laravel_source_invalid")
        );
        let none = json!({"composer.json": null});
        let f = facts(ProjectType::NodePackage, &paths, none.as_object().unwrap());
        assert_eq!(
            f,
            Facts {
                php_version: None,
                laravel: false,
                source_profile_error: None
            }
        );
    }

    #[test]
    fn the_type_is_detected_from_the_same_files() {
        let files = |v: Value| v.as_object().unwrap().clone();
        let detected_type = |f: &Map<String, Value>| detected_type("", f);
        assert_eq!(
            detected_type(&files(
                json!({"composer.json": {"mode": "100644", "content": LARAVEL},
                "artisan": {"mode": "100755"}})
            )),
            Some(ProjectType::LaravelApp)
        );
        assert_eq!(
            detected_type(&files(json!({"composer.json": {"mode": "100644",
                "content": r#"{"require": {"illuminate/support": "^12"}}"#}}))),
            Some(ProjectType::LaravelPackage)
        );
        assert_eq!(
            detected_type(&files(json!({"composer.json": {"mode": "100644",
                "content": r#"{"require": {"symfony/framework-bundle": "^7"}}"#}, "bin/console": {"mode": "100755"}}))),
            Some(ProjectType::SymfonyApp)
        );
        assert_eq!(
            detected_type(&files(
                json!({"package.json": {"mode": "100644", "content": "{}"}})
            )),
            Some(ProjectType::NodePackage)
        );
        assert_eq!(detected_type(&files(json!({}))), None);
        let app = json!({"apps/web/composer.json": {"mode": "100644", "content": LARAVEL},
            "apps/web/artisan": {"mode": "100755"}});
        assert_eq!(
            super::detected_type("apps/web", &files(app)),
            Some(ProjectType::LaravelApp)
        );
        assert_eq!(
            read_paths(ProjectType::Monorepo, Some("apps/web/public")),
            [
                "apps/web/.env.example",
                "composer.json",
                "apps/web/artisan",
                "apps/web/composer.json",
                "apps/web/bin/console",
                "apps/web/package.json"
            ]
        );
    }
}
