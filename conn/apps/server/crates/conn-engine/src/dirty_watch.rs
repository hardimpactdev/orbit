//! Lightweight OS filesystem dirty watcher (`inotify` on Linux, `FSEvents` on macOS) for
//! turn baseline checkpoint capture (`checkpoint.rs`).
//!
//! When a workspace is watched and stays clean (no working-tree edits, no `.git/HEAD` or branch
//! ref mutations, and no watcher overflow/rescan) since the previous turn's settled checkpoint,
//! pre-turn `capture_baseline` skips spawning `git` subprocesses completely (0 ms). Any file edit,
//! external git mutation, watcher error, or capacity eviction safely falls back to full git
//! baseline verification/capture.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::lock;

/// Hard cap on simultaneously watched workspaces to keep inotify/FSEvents handles bounded.
const MAX_WATCHED_WORKSPACES: usize = 16;
/// On Linux (`inotify`), each subdirectory consumes a kernel watch descriptor and path table
/// entry. Cap watched directories per repository and skip heavy generated trees so giant
/// monorepos or home directories can never exhaust inotify or bloat server RAM.
#[cfg(target_os = "linux")]
const MAX_LINUX_WATCH_DIRS: usize = 2048;

#[cfg(any(target_os = "linux", test))]
fn is_skipped_watch_dir(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            ".git"
                | "node_modules"
                | "target"
                | "vendor"
                | ".conn"
                | ".cache"
                | ".venv"
                | ".next"
                | "dist"
                | "build"
        )
    )
}

/// Collects directories under `root` up to `limit`, skipping heavy generated/ignored subtrees.
/// Returns `None` if the repository exceeds `limit` directories (caller falls back to git).
#[cfg(any(target_os = "linux", test))]
fn collect_bounded_watch_dirs(root: &Path, limit: usize) -> Option<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if dirs.len() >= limit {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        dirs.push(dir);
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() && !ft.is_symlink() && !is_skipped_watch_dir(&entry.file_name()) {
                stack.push(entry.path());
            }
        }
    }
    Some(dirs)
}

fn enabled() -> bool {
    std::env::var_os("CONN_DIRTY_WATCH").is_none_or(|v| v != "0")
}

/// Resolves the `.git` directory for a repository or linked worktree without spawning `git`.
fn resolve_git_dir(workspace: &Path) -> Option<PathBuf> {
    let dot_git = workspace.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let raw = content.trim().strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(raw);
        return Some(if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        });
    }
    None
}

/// Fast in-process fingerprint of `.git/HEAD` and (when symbolic) its target ref bytes.
/// Detects external `git commit` / `git checkout` / `git reset` even before OS events arrive.
fn read_head_fingerprint(workspace: &Path) -> Option<Vec<u8>> {
    let git_dir = resolve_git_dir(workspace)?;
    let head = std::fs::read(git_dir.join("HEAD")).ok()?;
    let mut fp = Vec::with_capacity(head.len() + 64);
    fp.extend_from_slice(&head);
    if let Ok(head_str) = std::str::from_utf8(&head)
        && let Some(sym) = head_str.trim().strip_prefix("ref:")
    {
        let sym = sym.trim();
        fp.push(b'\0');
        let ref_path = git_dir.join(sym);
        if let Ok(bytes) = std::fs::read(&ref_path) {
            fp.extend_from_slice(&bytes);
        } else {
            // Check commondir for worktrees / packed-refs.
            let common = std::fs::read_to_string(git_dir.join("commondir"))
                .ok()
                .map(|c| {
                    let p = PathBuf::from(c.trim());
                    if p.is_absolute() { p } else { git_dir.join(p) }
                })
                .unwrap_or_else(|| git_dir.clone());
            if let Ok(bytes) = std::fs::read(common.join(sym)) {
                fp.extend_from_slice(&bytes);
            } else if let Ok(packed) = std::fs::read_to_string(common.join("packed-refs")) {
                for line in packed.lines() {
                    if let Some((oid, name)) = line.split_once(' ')
                        && name.trim() == sym
                    {
                        fp.extend_from_slice(oid.as_bytes());
                        break;
                    }
                }
            }
        }
    }
    Some(fp)
}

/// True for internal Conn checkpoint ref / scratch index / loose git object / index-refresh paths
/// that cannot change a checkpoint's working-tree snapshot or `HEAD` parent.
///
/// Safety invariants:
/// - Any working-tree file edit reports a path outside `.git` (always marks dirty).
/// - Any `git commit` / `checkout` / `reset` / `pull` updates `.git/HEAD` or `.git/refs/heads/*`,
///   which is neither ignored here AND is also verified synchronously via [`read_head_fingerprint`].
/// - Checkpoints snapshot the whole working tree (`add -A` in a scratch index), so `.git/index`
///   refreshes from `git status` or staging do not alter the checkpoint tree.
fn is_internal_checkpoint_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("conn-checkpoint-index-")
        || s.contains("/.git/refs/conn")
        || s.contains("\\.git\\refs\\conn")
        || s.contains("/.git/logs/refs/conn")
        || s.contains("\\.git\\logs\\refs\\conn")
        || s.contains("/.git/objects")
        || s.contains("\\.git\\objects")
        || s.ends_with("/.git")
        || s.ends_with("\\.git")
        || s.ends_with("/.git/refs")
        || s.ends_with("\\.git\\refs")
        || s.ends_with("/.git/index")
        || s.ends_with("\\.git\\index")
        || s.ends_with("/.git/index.lock")
        || s.ends_with("\\.git\\index.lock")
}

struct CleanState {
    ref_name: String,
    head_fp: Vec<u8>,
    generation: u64,
}

struct WatchedWorkspace {
    _watcher: RecommendedWatcher,
    generation: Arc<AtomicU64>,
    clean: Option<CleanState>,
    last_used: u64,
}

#[derive(Default)]
struct State {
    tick: u64,
    workspaces: HashMap<PathBuf, WatchedWorkspace>,
}

/// Bounded per-engine workspace dirty tracker.
#[derive(Default)]
pub(crate) struct WorkspaceDirtyTracker {
    state: Mutex<State>,
}

impl WorkspaceDirtyTracker {
    fn canonical(cwd: &Path) -> PathBuf {
        std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
    }

    /// Ensures a watcher is attached to `cwd` (off the async worker thread on cold attach) and
    /// returns its current event generation token.
    ///
    /// Returns `None` if disabled, if `cwd` is not a git repository root/worktree, if a Linux
    /// repository exceeds `MAX_LINUX_WATCH_DIRS`, or if the OS watcher could not be initialized.
    pub(crate) async fn begin_capture(&self, cwd: &Path) -> Option<u64> {
        if !enabled() {
            return None;
        }
        let root = Self::canonical(cwd);
        // Fast path: already watched.
        {
            let mut state = lock(&self.state);
            state.tick = state.tick.wrapping_add(1);
            let tick = state.tick;
            if let Some(entry) = state.workspaces.get_mut(&root) {
                entry.last_used = tick;
                return Some(entry.generation.load(Ordering::Acquire));
            }
        }
        // Cold attach: never watch non-git directories (e.g. `$HOME`) and never block Tokio.
        let root_for_build = root.clone();
        let built = tokio::task::spawn_blocking(move || Self::build_watcher(&root_for_build))
            .await
            .ok()??;
        let mut state = lock(&self.state);
        state.tick = state.tick.wrapping_add(1);
        let tick = state.tick;
        if let Some(entry) = state.workspaces.get_mut(&root) {
            entry.last_used = tick;
            return Some(entry.generation.load(Ordering::Acquire));
        }
        if state.workspaces.len() >= MAX_WATCHED_WORKSPACES
            && let Some(oldest) = state
                .workspaces
                .iter()
                .min_by_key(|(_, w)| w.last_used)
                .map(|(k, _)| k.clone())
        {
            state.workspaces.remove(&oldest);
        }
        let (watcher, generation) = built;
        let token = generation.load(Ordering::Acquire);
        state.workspaces.insert(
            root,
            WatchedWorkspace {
                _watcher: watcher,
                generation,
                clean: None,
                last_used: tick,
            },
        );
        Some(token)
    }

    fn build_watcher(root: &Path) -> Option<(RecommendedWatcher, Arc<AtomicU64>)> {
        let git_dir = resolve_git_dir(root)?;
        let generation = Arc::new(AtomicU64::new(1));
        let gen_cb = Arc::clone(&generation);
        let mut watcher = RecommendedWatcher::new(
            move |res: Result<Event, notify::Error>| {
                let mark_dirty = match &res {
                    Ok(event) => {
                        if event.need_rescan() {
                            true
                        } else if matches!(event.kind, EventKind::Access(_)) {
                            false
                        } else {
                            event.paths.is_empty()
                                || event.paths.iter().any(|p| !is_internal_checkpoint_path(p))
                        }
                    }
                    Err(_) => true,
                };
                if mark_dirty {
                    gen_cb.fetch_add(1, Ordering::AcqRel);
                }
            },
            Config::default(),
        )
        .ok()?;
        #[cfg(target_os = "linux")]
        {
            let dirs = collect_bounded_watch_dirs(root, MAX_LINUX_WATCH_DIRS)?;
            for dir in dirs {
                if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
                    return None;
                }
            }
            let _ = watcher.watch(&git_dir, RecursiveMode::NonRecursive);
        }
        #[cfg(not(target_os = "linux"))]
        {
            if watcher.watch(root, RecursiveMode::Recursive).is_err() {
                return None;
            }
            // For linked git worktrees whose `.git` points outside `root`, watch that gitdir too
            // so external commits/checkouts mark dirty promptly.
            if !git_dir.starts_with(root) {
                let _ = watcher.watch(&git_dir, RecursiveMode::NonRecursive);
            }
        }
        Some((watcher, generation))
    }

    /// Marks `cwd` clean at `ref_name` iff no filesystem event occurred since `gen_before`.
    pub(crate) fn record_clean(&self, cwd: &Path, ref_name: &str, gen_before: Option<u64>) {
        let Some(gen_before) = gen_before else {
            return;
        };
        let Some(head_fp) = read_head_fingerprint(cwd) else {
            return;
        };
        let root = Self::canonical(cwd);
        let mut state = lock(&self.state);
        let Some(entry) = state.workspaces.get_mut(&root) else {
            return;
        };
        if entry.generation.load(Ordering::Acquire) != gen_before {
            // Files changed while git capture was running; stay conservatively dirty.
            entry.clean = None;
            return;
        }
        entry.clean = Some(CleanState {
            ref_name: ref_name.to_owned(),
            head_fp,
            generation: gen_before,
        });
    }

    /// Marks `cwd` explicitly dirty (e.g. after rollback or external mutation).
    pub(crate) fn mark_dirty(&self, cwd: &Path) {
        let root = Self::canonical(cwd);
        let mut state = lock(&self.state);
        if let Some(entry) = state.workspaces.get_mut(&root) {
            entry.generation.fetch_add(1, Ordering::AcqRel);
            entry.clean = None;
        }
    }

    /// Returns `true` iff `cwd` is actively watched, has had zero filesystem events since
    /// `expected_ref` was captured, and `.git/HEAD` + its target ref bytes are unchanged.
    pub(crate) fn baseline_is_clean(&self, cwd: &Path, expected_ref: &str) -> bool {
        if !enabled() {
            return false;
        }
        let root = Self::canonical(cwd);
        let (expected_fp, generation, clean_gen) = {
            let mut state = lock(&self.state);
            state.tick = state.tick.wrapping_add(1);
            let tick = state.tick;
            let Some(entry) = state.workspaces.get_mut(&root) else {
                return false;
            };
            entry.last_used = tick;
            match &entry.clean {
                Some(clean)
                    if clean.ref_name == expected_ref
                        && entry.generation.load(Ordering::Acquire) == clean.generation =>
                {
                    (
                        clean.head_fp.clone(),
                        Arc::clone(&entry.generation),
                        clean.generation,
                    )
                }
                _ => return false,
            }
        };
        // Fast non-subprocess verification of `.git/HEAD` + branch ref bytes, plus a post-I/O
        // generation check so an edit arriving during fingerprint read cannot pass as clean.
        match read_head_fingerprint(&root) {
            Some(current_fp)
                if current_fp == expected_fp && generation.load(Ordering::Acquire) == clean_gen =>
            {
                true
            }
            _ => {
                self.mark_dirty(&root);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn init_git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@local")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@local")
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        run(&["add", "."]);
        run(&["-c", "commit.gpgsign=false", "commit", "-qm", "init"]);
    }

    #[tokio::test]
    async fn clean_repo_skips_until_file_edit_or_git_commit() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "conn-dirty-watch-test-{}-{stamp}",
            std::process::id(),
        ));
        init_git_repo(&root);
        let tracker = WorkspaceDirtyTracker::default();

        // Initially unknown -> conservatively dirty.
        assert!(!tracker.baseline_is_clean(&root, "refs/conn/ordinal/1"));

        // Attach watcher and record clean after capture.
        let token = tracker.begin_capture(&root).await;
        assert!(token.is_some());
        tracker.record_clean(&root, "refs/conn/ordinal/1", token);
        assert!(tracker.baseline_is_clean(&root, "refs/conn/ordinal/1"));
        assert!(!tracker.baseline_is_clean(&root, "refs/conn/ordinal/2"));

        // Mutating a working tree file marks dirty via OS watcher.
        std::fs::write(root.join("README.md"), "modified\n").unwrap();
        let mut saw_dirty = false;
        for _ in 0..40 {
            if !tracker.baseline_is_clean(&root, "refs/conn/ordinal/1") {
                saw_dirty = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_dirty, "file edit must invalidate clean state");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn git_commit_invalidates_clean_state_immediately_via_head_fingerprint() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "conn-dirty-watch-head-{}-{stamp}",
            std::process::id(),
        ));
        init_git_repo(&root);
        let tracker = WorkspaceDirtyTracker::default();

        let token = tracker.begin_capture(&root).await;
        assert!(token.is_some());
        tracker.record_clean(&root, "refs/conn/ordinal/2", token);
        assert!(tracker.baseline_is_clean(&root, "refs/conn/ordinal/2"));

        let status = Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "second",
            ])
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(
            !tracker.baseline_is_clean(&root, "refs/conn/ordinal/2"),
            "external git commit must invalidate clean state immediately via HEAD fingerprint"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn generation_bump_invalidates_recorded_clean_state_without_lost_update() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "conn-dirty-watch-gen-{}-{stamp}",
            std::process::id(),
        ));
        init_git_repo(&root);
        let tracker = WorkspaceDirtyTracker::default();

        let token = tracker.begin_capture(&root).await;
        assert!(token.is_some());
        tracker.record_clean(&root, "refs/conn/ordinal/1", token);
        assert!(tracker.baseline_is_clean(&root, "refs/conn/ordinal/1"));

        // Simulate a watcher callback bumping generation concurrently with or after record_clean.
        let canon = WorkspaceDirtyTracker::canonical(&root);
        let gen_arc = {
            let state = lock(&tracker.state);
            Arc::clone(&state.workspaces[&canon].generation)
        };
        gen_arc.fetch_add(1, Ordering::AcqRel);
        assert!(
            !tracker.baseline_is_clean(&root, "refs/conn/ordinal/1"),
            "generation mismatch must always invalidate clean state"
        );

        // Stale capture token cannot overwrite the bumped generation back to clean.
        tracker.record_clean(&root, "refs/conn/ordinal/1", token);
        assert!(
            !tracker.baseline_is_clean(&root, "refs/conn/ordinal/1"),
            "stale capture token must be rejected after generation bump"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn non_git_directory_is_never_watched_and_bounded_walk_enforces_cap() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "conn-dirty-watch-nongit-{}-{stamp}",
            std::process::id(),
        ));
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        let tracker = WorkspaceDirtyTracker::default();
        assert!(
            tracker.begin_capture(&root).await.is_none(),
            "non-git directories such as $HOME must never attach recursive watchers"
        );
        // Bounded walk skips node_modules and honors the cap.
        let dirs = collect_bounded_watch_dirs(&root, 10).unwrap();
        assert!(
            dirs.iter()
                .all(|d| !d.to_string_lossy().contains("node_modules"))
        );
        assert!(collect_bounded_watch_dirs(&root, 1).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn internal_checkpoint_paths_are_filtered() {
        assert!(is_internal_checkpoint_path(Path::new(
            "/repo/.git/refs/conn/orchestration-v2/checkpoints/abc/ordinal/1"
        )));
        assert!(is_internal_checkpoint_path(Path::new(
            "/repo/.git/conn-checkpoint-index-1234"
        )));
        assert!(is_internal_checkpoint_path(Path::new(
            "/repo/.git/objects/ab/cdef0123456789"
        )));
        assert!(!is_internal_checkpoint_path(Path::new("/repo/src/main.rs")));
        assert!(!is_internal_checkpoint_path(Path::new("/repo/.git/HEAD")));
    }

    #[tokio::test]
    async fn real_git_checkpoint_capture_stays_clean_and_accelerates_baseline_check() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "conn-dirty-watch-bench-{}-{stamp}",
            std::process::id(),
        ));
        init_git_repo(&root);
        let tracker = WorkspaceDirtyTracker::default();
        let reference = conn_vcs::checkpoint::checkpoint_ref("scope:bench", 1);

        let token = tracker.begin_capture(&root).await;
        assert!(token.is_some());
        let captured = conn_vcs::checkpoint::capture(&root, &reference)
            .await
            .expect("git capture");
        assert_eq!(captured, conn_vcs::checkpoint::Captured::Ready);
        // Wait briefly for any async OS watcher events from git::capture itself.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        tracker.record_clean(&root, &reference, token);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert!(
            tracker.baseline_is_clean(&root, &reference),
            "git::capture's own internal object/ref writes must not spuriously dirty the workspace"
        );

        // Same-clock microbenchmark: 25 clean baseline checks vs 25 legacy git probe+has_ref calls.
        let iters = 25u32;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            assert!(tracker.baseline_is_clean(&root, &reference));
        }
        let fast_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            assert!(conn_vcs::checkpoint::is_repository(&root).await.unwrap());
            assert!(
                conn_vcs::checkpoint::has_ref(&root, &reference)
                    .await
                    .unwrap()
            );
        }
        let legacy_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

        eprintln!(
            "M1.2_MICROBENCH fast_clean_ms={fast_ms:.4} legacy_git_probe_has_ref_ms={legacy_ms:.2} speedup={:.1}x",
            legacy_ms / fast_ms.max(0.0001)
        );
        assert!(
            fast_ms < 1.0 && fast_ms < legacy_ms / 10.0,
            "expected clean baseline check ({fast_ms:.4} ms) to be >10x faster than git spawns ({legacy_ms:.2} ms)"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
