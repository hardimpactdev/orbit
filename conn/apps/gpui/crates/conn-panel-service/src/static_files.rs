//! Static files under `/panels/<id>/...`, with strict containment in the add-on's root (the
//! rules of `conn-panel-browser`'s `web_bridge.rs`).
//!
//! The relative path is percent-decoded; a NUL, a backslash, a leading `/` or a `..` component
//! is refused. It resolves against the canonical root first, and only when nothing is there
//! against the entry file's directory (so `GET /panels/<id>/` serving `dist/index.html` lets the
//! page load `./assets/...`); a refusal of the first candidate is final. The file must
//! canonicalize to a regular file beneath the root (a symlink out of it is refused) and be at
//! most [`MAX_STATIC_FILE_BYTES`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

/// The largest static file served.
pub(crate) const MAX_STATIC_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// A session's static files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StaticRoot {
    /// The add-on directory.
    pub(crate) root_dir: PathBuf,
    /// The entry file, relative to the root (validated).
    pub(crate) entry_rel_path: String,
}

/// Why a static request is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaticError {
    /// `403`.
    Forbidden,
    /// `404`.
    NotFound,
}

/// Percent-decodes a URL path into UTF-8; `None` on a malformed escape or invalid UTF-8.
pub(crate) fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hi = char::from(hex[0]).to_digit(16)?;
            let lo = char::from(hex[1]).to_digit(16)?;
            out.push(u8::try_from((hi << 4) | lo).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Checks a relative path written by the shell or the page: no NUL, no backslash, not absolute,
/// no `..`; `.` components drop out. `None` when it is refused; empty when nothing is left.
pub(crate) fn clean_relative(path: &str) -> Option<Vec<String>> {
    if path.contains('\0') || path.contains('\\') || path.starts_with('/') {
        return None;
    }
    let mut segments = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(segment) => segments.push(segment.to_str()?.to_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(segments)
}

/// Resolves the request path below `/panels/<id>/` (still percent-encoded) to a file inside
/// `root`.
pub(crate) fn resolve(root: &StaticRoot, raw_rel: &str) -> Result<PathBuf, StaticError> {
    let canonical_root = fs::canonicalize(&root.root_dir).map_err(|_| StaticError::NotFound)?;
    let rel = if raw_rel.is_empty() {
        root.entry_rel_path.clone()
    } else {
        let decoded = percent_decode_path(raw_rel).ok_or(StaticError::Forbidden)?;
        let segments = clean_relative(&decoded).ok_or(StaticError::Forbidden)?;
        if segments.is_empty() {
            root.entry_rel_path.clone()
        } else {
            segments.join("/")
        }
    };
    let check = |candidate: PathBuf| -> Result<PathBuf, StaticError> {
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StaticError::NotFound);
            }
            Err(_) => return Err(StaticError::Forbidden),
        };
        if !canonical.starts_with(&canonical_root) {
            return Err(StaticError::Forbidden);
        }
        let meta = fs::metadata(&canonical).map_err(|_| StaticError::NotFound)?;
        if !meta.is_file() {
            return Err(StaticError::NotFound);
        }
        if meta.len() > MAX_STATIC_FILE_BYTES {
            return Err(StaticError::Forbidden);
        }
        Ok(canonical)
    };
    match check(canonical_root.join(&rel)) {
        Ok(path) => Ok(path),
        Err(StaticError::Forbidden) => Err(StaticError::Forbidden),
        Err(StaticError::NotFound) => {
            match Path::new(&root.entry_rel_path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(entry_parent) => check(canonical_root.join(entry_parent).join(&rel)),
                None => Err(StaticError::NotFound),
            }
        }
    }
}

/// Reads a resolved file: opened without following a symlink swapped in since it resolved, and
/// required to still be a regular file within the size cap.
pub(crate) fn read(path: &Path) -> Result<Vec<u8>, StaticError> {
    let file: File = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| StaticError::NotFound)?;
    let meta = file.metadata().map_err(|_| StaticError::NotFound)?;
    if !meta.is_file() {
        return Err(StaticError::NotFound);
    }
    if meta.len() > MAX_STATIC_FILE_BYTES {
        return Err(StaticError::Forbidden);
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATIC_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StaticError::NotFound)?;
    if bytes.len() as u64 > MAX_STATIC_FILE_BYTES {
        return Err(StaticError::Forbidden);
    }
    Ok(bytes)
}

/// The `Content-Type` of a file, by extension.
pub(crate) fn content_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, StaticRoot) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("addon");
        fs::create_dir_all(root.join("dist/assets")).expect("dirs");
        fs::write(root.join("dist/index.html"), "<html>entry</html>").expect("entry");
        fs::write(root.join("dist/assets/app.js"), "app()").expect("asset");
        fs::write(root.join("top.txt"), "top").expect("top");
        fs::write(dir.path().join("secret.txt"), "secret").expect("secret");
        let root = StaticRoot {
            root_dir: root,
            entry_rel_path: "dist/index.html".into(),
        };
        (dir, root)
    }

    #[test]
    fn entry_root_and_entry_parent_fallback_resolve() {
        let (_dir, root) = fixture();
        let entry = resolve(&root, "").expect("entry");
        assert!(entry.ends_with("dist/index.html"), "{entry:?}");
        assert!(
            resolve(&root, "./")
                .expect("dot")
                .ends_with("dist/index.html"),
            "dot"
        );
        assert!(
            resolve(&root, "top.txt").expect("top").ends_with("top.txt"),
            "root first"
        );
        assert!(
            resolve(&root, "assets/app.js")
                .expect("fallback")
                .ends_with("dist/assets/app.js"),
            "beside the entry"
        );
        assert!(
            resolve(&root, "dist/assets/%61pp.js")
                .expect("decoded")
                .ends_with("app.js"),
            "percent-decoded"
        );
        assert_eq!(
            resolve(&root, "missing.js"),
            Err(StaticError::NotFound),
            "missing"
        );
        assert_eq!(
            resolve(&root, "dist"),
            Err(StaticError::NotFound),
            "a directory"
        );
        assert_eq!(
            read(&entry).expect("read"),
            b"<html>entry</html>",
            "content"
        );
    }

    #[test]
    fn traversal_and_symlinks_out_of_the_root_are_forbidden() {
        let (dir, root) = fixture();
        for bad in [
            "../secret.txt",
            "%2e%2e/secret.txt",
            "dist/%2E%2E/%2E%2E/secret.txt",
            "%2fetc%2fpasswd",
            "dist%5c..%5csecret.txt",
            "a%00b",
            "%zz",
            "%c3%28",
        ] {
            assert_eq!(resolve(&root, bad), Err(StaticError::Forbidden), "{bad}");
        }
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), root.root_dir.join("leak"))
            .expect("symlink");
        assert_eq!(
            resolve(&root, "leak"),
            Err(StaticError::Forbidden),
            "symlink out"
        );
        std::os::unix::fs::symlink(
            dir.path().join("secret.txt"),
            root.root_dir.join("dist/assets/leak.js"),
        )
        .expect("symlink");
        assert_eq!(
            resolve(&root, "assets/leak.js"),
            Err(StaticError::Forbidden),
            "symlink out through the fallback"
        );
        // A symlink inside the root is fine.
        std::os::unix::fs::symlink(root.root_dir.join("top.txt"), root.root_dir.join("inner"))
            .expect("symlink");
        assert!(resolve(&root, "inner").is_ok(), "inside");
        // A refusal of the first candidate is final, even when the fallback would exist.
        fs::write(root.root_dir.join("dist/assets/x.js"), "x").expect("x");
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), root.root_dir.join("assets"))
            .expect("symlink");
        assert_eq!(
            resolve(&root, "assets/x.js"),
            Err(StaticError::Forbidden),
            "no fallback past a refusal"
        );
    }

    #[test]
    fn clean_relative_refuses_what_could_escape() {
        assert_eq!(
            clean_relative("dist/./index.html"),
            Some(vec!["dist".to_owned(), "index.html".to_owned()]),
            "clean"
        );
        assert_eq!(clean_relative("../x"), None, "parent");
        assert_eq!(clean_relative("/abs"), None, "absolute");
        assert_eq!(clean_relative("a\\b"), None, "backslash");
        assert_eq!(clean_relative("a\0b"), None, "nul");
        assert_eq!(clean_relative("."), Some(Vec::new()), "nothing left");
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(
            content_type_for_path(Path::new("a/INDEX.HTML")),
            "text/html; charset=utf-8",
            "html"
        );
        assert_eq!(
            content_type_for_path(Path::new("a.wasm")),
            "application/wasm",
            "wasm"
        );
        assert_eq!(
            content_type_for_path(Path::new("a")),
            "application/octet-stream",
            "none"
        );
    }
}
