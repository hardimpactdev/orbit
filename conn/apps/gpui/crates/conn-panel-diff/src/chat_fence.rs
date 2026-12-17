//! Reads a closed `diff` fence from a chat message into the files the Diff panel draws.
//!
//! The panel's parser reads Git's own output. A diff in a message is often written by hand:
//! files follow one another with only `---`/`+++` lines and no `diff --git`, a fragment has no
//! file header at all, and the `@@` counts are not always right. This adapter checks every line
//! of the fence, cuts it into one section per file and gives each section to the shared parser.
//! It gives up, and the chat shows the fence as source, whenever the preview would drop or guess
//! at something:
//!
//! - a hunk line without its ` `, `+`, `-` or `\` prefix, a malformed `@@` header, text that is
//!   neither Git metadata nor part of a hunk, a file or hunk without lines;
//! - `---`/`+++`/`@@` inside a hunk that could start the next file as well as continue the hunk.
//!
//! A new file without `diff --git` starts at a `---` line followed by a `+++` line and a valid
//! `@@` header. Inside a hunk, the hunk's `@@` counts decide only that case: when they are
//! already used up, it is a new file; when the two lines would use them up exactly, either
//! reading is plausible and the fence stays source; otherwise (the counts are simply wrong) it is
//! a new file. Anywhere else, header-like `---`/`+++` lines are removed and added lines.
//!
//! A bare hunk has no file for the shared parser to put it in. The adapter gives it a transient
//! `---`/`+++` pair for parsing only and drops the path again: the file shows unnamed, with
//! plain highlighting. The fence's text itself is never changed, so Source and Copy stay exact.

use conn_state::diff_parser::{DiffFile, parse_unified_diff};

/// The files of a `diff` fence, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceDiff {
    pub files: Vec<FenceFile>,
}

impl FenceDiff {
    /// Rows the preview draws: a header per hunk, its lines and their no-newline markers.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.files
            .iter()
            .map(|file| {
                file.no_newline.len()
                    + file
                        .diff
                        .hunks
                        .iter()
                        .map(|hunk| hunk.lines.len() + 1)
                        .sum::<usize>()
            })
            .sum()
    }
}

/// One file of a fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceFile {
    pub diff: DiffFile,
    /// Whether the fence names the file. A bare hunk has no path to show.
    pub named: bool,
    /// The `\ No newline at end of file` markers: the hunk, the number of its lines before the
    /// marker, and the marker as written.
    pub no_newline: Vec<(usize, usize, String)>,
}

/// One file's lines in the fence, before the shared parser reads them.
#[derive(Default)]
struct Section {
    start: usize,
    /// It has a `---`/`+++` pair.
    has_paths: bool,
    /// Lines of each hunk, without markers.
    hunk_lines: Vec<usize>,
    no_newline: Vec<(usize, usize, String)>,
}

/// Git's extended header lines, kept in Source and Copy and not drawn.
const GIT_METADATA: &[&str] = &[
    "index ",
    "old mode ",
    "new mode ",
    "deleted file mode ",
    "new file mode ",
    "similarity index ",
    "dissimilarity index ",
    "rename from ",
    "rename to ",
    "copy from ",
    "copy to ",
];

/// The path of a `---` or `+++` line, without a tab-separated timestamp.
fn header_path<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let path = line.strip_prefix(prefix)?;
    let path = path.split('\t').next().unwrap_or(path).trim_end();
    (!path.is_empty() && !path.starts_with(' ')).then_some(path)
}

/// The transient file header that lets the shared parser read a bare hunk.
const TRANSIENT_HEADER: &str = "--- a\n+++ b\n";

/// The old and new line counts of a valid `@@` hunk header, as the shared parser reads it.
fn hunk_counts(line: &str) -> Option<(u32, u32)> {
    if !line.starts_with("@@ ") {
        return None;
    }
    let hunk = parse_unified_diff(&format!("{TRANSIENT_HEADER}{line}\n"))
        .pop()?
        .hunks
        .pop()?;
    Some((hunk.old_count, hunk.new_count))
}

/// Whether lines `at..at + 3` are `--- old`, `+++ new` and a valid `@@` header.
fn file_header_at(lines: &[&str], at: usize) -> bool {
    let (Some(old), Some(new), Some(hunk)) = (
        lines.get(at).and_then(|line| header_path(line, "--- ")),
        lines.get(at + 1).and_then(|line| header_path(line, "+++ ")),
        lines.get(at + 2),
    ) else {
        return false;
    };
    !(old == "/dev/null" && new == "/dev/null") && hunk_counts(hunk).is_some()
}

/// The fence's files, or `None` when the preview would lose or guess at any of its text.
#[must_use]
pub fn parse_fence(source: &str) -> Option<FenceDiff> {
    let lines: Vec<&str> = source.lines().collect();
    let mut sections: Vec<Section> = Vec::new();
    // The old and new lines the open hunk's header says are still to come.
    let mut open_hunk: Option<(u32, u32)> = None;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.starts_with("diff --git ") {
            sections.push(Section {
                start: at,
                ..Section::default()
            });
            open_hunk = None;
            at += 1;
            continue;
        }
        if file_header_at(&lines, at) {
            let new_file = match (sections.last_mut(), open_hunk) {
                (None, _) => true,
                // The paths of a `diff --git` file, or a second pair before any hunk.
                (Some(section), None) if section.has_paths => return None,
                (Some(_), None) => false,
                // Two more lines (one old, one new) would close the hunk exactly.
                (Some(_), Some((1, 1))) => return None,
                // The hunk is complete, or its counts are wrong either way.
                (Some(_), Some(_)) => true,
            };
            if new_file {
                sections.push(Section {
                    start: at,
                    ..Section::default()
                });
            }
            if let Some(section) = sections.last_mut() {
                section.has_paths = true;
            }
            open_hunk = None;
            at += 2;
            continue;
        }
        if let Some(counts) = hunk_counts(line) {
            if sections.is_empty() {
                // A bare hunk: an unnamed file.
                sections.push(Section {
                    start: at,
                    ..Section::default()
                });
            }
            let section = sections.last_mut()?;
            section.hunk_lines.push(0);
            open_hunk = Some(counts);
            at += 1;
            continue;
        }
        let section = sections.last_mut()?;
        match (open_hunk.as_mut(), line.chars().next()) {
            (Some(left), Some(sign @ (' ' | '+' | '-'))) => {
                if sign != '+' {
                    left.0 = left.0.saturating_sub(1);
                }
                if sign != '-' {
                    left.1 = left.1.saturating_sub(1);
                }
                *section.hunk_lines.last_mut()? += 1;
            }
            (Some(_), Some('\\')) => {
                let hunk = section.hunk_lines.len().checked_sub(1)?;
                let before = *section.hunk_lines.last()?;
                if before == 0 {
                    return None;
                }
                section.no_newline.push((hunk, before, line.to_owned()));
            }
            (None, _) if !section.has_paths && GIT_METADATA.iter().any(|m| line.starts_with(m)) => {
            }
            // A blank line without its space, prose, a binary or anything else unread.
            _ => return None,
        }
        at += 1;
    }

    let mut files = Vec::with_capacity(sections.len());
    let ends: Vec<usize> = sections
        .iter()
        .skip(1)
        .map(|section| section.start)
        .chain([lines.len()])
        .collect();
    for (section, end) in sections.into_iter().zip(ends) {
        if section.hunk_lines.is_empty() || section.hunk_lines.contains(&0) {
            return None;
        }
        let bare = !section.has_paths && !lines[section.start].starts_with("diff --git ");
        let mut text = if bare {
            TRANSIENT_HEADER.to_owned()
        } else {
            String::new()
        };
        text.push_str(&lines[section.start..end].join("\n"));
        let mut parsed = parse_unified_diff(&text);
        // The shared parser must read exactly the lines this adapter counted.
        let mut diff = parsed.pop()?;
        let read: Vec<usize> = diff.hunks.iter().map(|hunk| hunk.lines.len()).collect();
        if !parsed.is_empty() || diff.is_binary || read != section.hunk_lines {
            return None;
        }
        if bare {
            diff.old_path = None;
            diff.new_path = None;
            diff.display_path = String::new();
        }
        let named = diff.old_path.is_some() || diff.new_path.is_some();
        files.push(FenceFile {
            diff,
            named,
            no_newline: section.no_newline,
        });
    }
    (!files.is_empty()).then_some(FenceDiff { files })
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_state::diff_parser::DiffLineKind;

    /// The example from #319, whose `+18,12` count is one more than its lines.
    const COALESCER: &str = "\
--- a/packages/client/src/stream/coalescer.ts
+++ b/packages/client/src/stream/coalescer.ts
@@ -18,9 +18,12 @@ export class FrameCoalescer {
   private schedule(): void {
     if (this.scheduled) return;
     this.scheduled = true;
-    setTimeout(() => {
+    requestAnimationFrame(() => {
       this.scheduled = false;
-      this.flushNow();
+      if (this.buffer.length > 0) {
+        this.flushNow();
+      }
     });
   }
 }";

    fn kinds(file: &FenceFile) -> String {
        file.diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .map(|line| match line.kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
            })
            .collect()
    }

    #[test]
    fn the_coalescer_fixture_reads_as_one_file_of_thirteen_rows() {
        let diff = parse_fence(COALESCER).expect("a diff");
        assert_eq!(diff.files.len(), 1);
        let file = &diff.files[0];
        assert!(file.named);
        assert_eq!(
            file.diff.display_path,
            "packages/client/src/stream/coalescer.ts"
        );
        assert_eq!((file.diff.additions, file.diff.deletions), (4, 2));
        let hunk = &file.diff.hunks[0];
        assert_eq!(
            hunk.header,
            "@@ -18,9 +18,12 @@ export class FrameCoalescer {"
        );
        assert_eq!(hunk.lines.len(), 13);
        let old: Vec<u32> = hunk.lines.iter().filter_map(|l| l.old_line).collect();
        let new: Vec<u32> = hunk.lines.iter().filter_map(|l| l.new_line).collect();
        assert_eq!(old, (18..=26).collect::<Vec<_>>());
        assert_eq!(new, (18..=28).collect::<Vec<_>>());
        assert_eq!(kinds(file), "   -+ -+++   ");
        assert_eq!(diff.row_count(), 14, "a hunk header and 13 lines");
    }

    #[test]
    fn hunks_of_one_file_stay_in_order() {
        let source =
            "--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n@@ -10 +10,2 @@ fn x()\n x\n+y";
        let diff = parse_fence(source).expect("a diff");
        assert_eq!(diff.files.len(), 1);
        let hunks = &diff.files[0].diff.hunks;
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[1].lines[1].new_line, Some(11));
    }

    #[test]
    fn files_without_git_headers_split_at_each_header_pair() {
        let source = "--- a/one.ts\n+++ b/one.ts\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n--- a/two.py\n+++ b/two.py\n@@ -5 +5 @@\n-x\n+y";
        let diff = parse_fence(source).expect("a diff");
        let paths: Vec<_> = diff
            .files
            .iter()
            .map(|f| f.diff.display_path.as_str())
            .collect();
        assert_eq!(paths, ["one.ts", "two.py"]);
        assert_eq!(kinds(&diff.files[0]), " -+");
        assert_eq!(kinds(&diff.files[1]), "-+");
    }

    /// A hand-written hunk whose counts are wrong still ends at the next file's header.
    #[test]
    fn wrong_counts_do_not_hide_the_next_file() {
        let source = "--- a/one.ts\n+++ b/one.ts\n@@ -1,9 +1,9 @@\n a\n-b\n+c\n--- a/two.ts\n+++ b/two.ts\n@@ -1 +1 @@\n-x\n+y";
        let diff = parse_fence(source).expect("a diff");
        assert_eq!(diff.files.len(), 2);
    }

    #[test]
    fn git_files_keep_their_metadata_out_of_the_rows() {
        let source = "diff --git a/src/lib.rs b/src/lib.rs\nindex 1111111..2222222 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/new.md b/new.md\nnew file mode 100644\nindex 0000000..3333333\n--- /dev/null\n+++ b/new.md\n@@ -0,0 +1,2 @@\n+# New\n+text\n\\ No newline at end of file";
        let diff = parse_fence(source).expect("a diff");
        let paths: Vec<_> = diff
            .files
            .iter()
            .map(|f| f.diff.display_path.as_str())
            .collect();
        assert_eq!(paths, ["src/lib.rs", "new.md"]);
        assert_eq!(
            diff.files[0].diff.index.as_deref(),
            Some("1111111..2222222 100644")
        );
        assert_eq!(
            (diff.files[1].diff.additions, diff.files[1].diff.deletions),
            (2, 0)
        );
        assert_eq!(
            diff.files[1].no_newline,
            [(0, 2, "\\ No newline at end of file".to_owned())]
        );
        assert_eq!(diff.row_count(), 2 + 1 + 3 + 1);
    }

    /// `--- ` and `+++ ` lines that are not followed by a hunk header are content.
    #[test]
    fn header_like_lines_inside_a_hunk_stay_content() {
        let source = "--- a/notes.sql\n+++ b/notes.sql\n@@ -1,3 +1,3 @@\n keep\n--- a/old comment\n+++ b/new comment\n tail";
        let diff = parse_fence(source).expect("a diff");
        assert_eq!(diff.files.len(), 1);
        let lines = &diff.files[0].diff.hunks[0].lines;
        assert_eq!(lines[1].text, "-- a/old comment");
        assert_eq!(lines[2].text, "++ b/new comment");
        assert_eq!(kinds(&diff.files[0]), " -+ ");
    }

    /// The counts say the pair closes the hunk, and the pair also opens a new file.
    #[test]
    fn a_pair_that_fits_both_readings_stays_source() {
        let source = "--- a/a.sql\n+++ b/a.sql\n@@ -1,2 +1,2 @@\n keep\n--- a/b.sql\n+++ b/b.sql\n@@ -1 +1 @@\n-x\n+y";
        assert_eq!(parse_fence(source), None);
    }

    #[test]
    fn hunk_headers_are_read_by_the_shared_parser() {
        assert_eq!(
            hunk_counts("@@ -18,9 +18,12 @@ export class X {"),
            Some((9, 12))
        );
        assert_eq!(hunk_counts("@@ -1 +1 @@"), Some((1, 1)));
        for line in [
            "@@ nope @@",
            "@@ -1 +1",
            "@@-1 +1 @@",
            " @@ -1 +1 @@",
            "-1 +1",
        ] {
            assert_eq!(hunk_counts(line), None, "{line:?}");
        }
    }

    /// Bare hunks after a named file belong to it; a bare hunk before one is its own file.
    #[test]
    fn a_bare_hunk_before_a_named_file_stays_apart() {
        let source =
            "@@ -1 +1 @@\n-a\n+b\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-c\n+d\n@@ -9 +9 @@\n-e\n+f";
        let diff = parse_fence(source).expect("a diff");
        let named: Vec<_> = diff
            .files
            .iter()
            .map(|f| (f.named, f.diff.hunks.len()))
            .collect();
        assert_eq!(named, [(false, 1), (true, 2)]);
    }

    #[test]
    fn a_bare_hunk_is_one_unnamed_file() {
        let diff = parse_fence("@@ -3,3 +3,3 @@\n a\n-b\n+c\n \n d").expect("a diff");
        let file = &diff.files[0];
        assert!(!file.named);
        assert_eq!(file.diff.display_path, "", "no invented path");
        assert_eq!(
            (file.diff.old_path.as_deref(), file.diff.new_path.as_deref()),
            (None, None)
        );
        assert_eq!((file.diff.additions, file.diff.deletions), (1, 1));
        assert_eq!(file.diff.hunks[0].header, "@@ -3,3 +3,3 @@");
        assert_eq!(
            (
                file.diff.hunks[0].lines[0].old_line,
                file.diff.hunks[0].lines[2].new_line
            ),
            (Some(3), Some(4))
        );
        assert_eq!(kinds(file), " -+  ");
        let blank = &file.diff.hunks[0].lines[3];
        assert_eq!(
            (blank.text.as_str(), blank.old_line),
            ("", Some(5)),
            "a real blank context line"
        );
    }

    #[test]
    fn anything_the_preview_would_lose_keeps_the_fence_as_source() {
        for source in [
            // A blank line without its space prefix.
            "--- a/a\n+++ b/a\n@@ -1,3 +1,3 @@\n a\n\n b",
            // Prose after the hunk.
            "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\nThat is all.",
            // Prose before it.
            "Here:\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b",
            // A malformed hunk header.
            "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n@@ broken @@\n+b",
            "--- a/a\n+++ b/a\n@@ -x +1 @@\n-a",
            // A file without hunks, a hunk without lines.
            "diff --git a/a b/a\nold mode 100644\nnew mode 100755\ndiff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-a\n+b",
            "--- a/a\n+++ b/a\n@@ -1 +1 @@",
            "--- a/a\n+++ b/a\n@@ -1 +1 @@\n@@ -5 +5 @@\n-a",
            // A binary file.
            "diff --git a/i.png b/i.png\nBinary files a/i.png and b/i.png differ",
            // A marker with no line before it.
            "@@ -1 +1 @@\n\\ No newline at end of file\n-a",
            // Metadata inside a hunk is not a hunk line.
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\nindex 1..2",
            // Only Git metadata.
            "index 1..2 100644",
            "",
            "plain text",
        ] {
            assert_eq!(parse_fence(source), None, "{source:?}");
        }
    }
}
