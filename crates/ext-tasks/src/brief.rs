//! Admission and backlog readiness share the same objective and brief checks.

pub(crate) mod draft;

use std::collections::BTreeMap;

use orbit_extension::Refusal;
use orbit_hub_operations::task::TaskObjective;
use serde::Serialize;
use serde_json::json;

use crate::trim_text;

/// The template a refusal returns, so a caller can fix a brief in one retry.
pub(crate) const REQUIRED_TEMPLATE: &str = "**Problem:**\n- What is broken or needed, with evidence.\n\n**Expected outcome:**\n- Observable result when done.\n\n**Guardrails:**\n- Decided: key choice. Must hold: invariant. Out of scope: exclusions.";

const REQUIRED_SECTIONS: [(&str, &str); 3] = [
    ("problem", "Problem"),
    ("expected outcome", "Expected outcome"),
    ("guardrails", "Guardrails"),
];

/// One reason a `backlog` task cannot move to `todo` yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Issue {
    /// The error code the move would answer with, such as `tasks.brief_invalid`.
    pub code: &'static str,
    pub message: String,
}

/// Whether a `backlog` task can move to `todo` now, and what stops it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Readiness {
    pub ready: bool,
    pub issues: Vec<Issue>,
}

pub(crate) fn assert_leaves_backlog(
    brief: &str,
    objectives: Option<&[TaskObjective]>,
) -> Result<(), Refusal> {
    crate::objective::require(objectives)?;
    let issues = group_brief_issues(brief);
    if issues.is_empty() {
        Ok(())
    } else {
        Err(brief_invalid(&issues))
    }
}

pub(crate) fn readiness(brief: &str, objectives: Option<&[TaskObjective]>) -> Readiness {
    let mut issues = Vec::new();
    if let Err(e) = crate::objective::require(objectives) {
        issues.push(Issue {
            code: e.code,
            message: e.message,
        });
    }
    issues.extend(group_brief_issues(brief).into_iter().map(|message| Issue {
        code: "tasks.brief_invalid",
        message,
    }));
    Readiness {
        ready: issues.is_empty(),
        issues,
    }
}

fn brief_invalid(issues: &[String]) -> Refusal {
    Refusal::new(
        422,
        "tasks.brief_invalid",
        "The task brief does not meet the todo brief contract.",
    )
    .with_details(json!({"issues": issues, "required_template": REQUIRED_TEMPLATE}))
}

fn group_brief_issues(brief: &str) -> Vec<String> {
    let sections = sections(brief);
    let mut issues = Vec::new();
    for (key, display) in REQUIRED_SECTIONS {
        match sections.get(key) {
            None => issues.push(format!(
                "Task brief is missing required section: {display} (use **{display}:** or ## {display} with at least one bullet or numbered list item)."
            )),
            Some(section) if !section.list_item => issues.push(format!(
                "Task brief section {display} must contain at least one bullet (- / *) or numbered (1. ) list item."
            )),
            Some(_) => {}
        }
    }
    if has_owner_marker(brief) {
        issues.push("Task brief contains an unresolved <Owner: question marker.".to_owned());
    }
    issues
}

fn has_owner_marker(brief: &str) -> bool {
    brief.to_lowercase().contains("<owner:")
}

#[derive(Debug, Default, Clone, Copy)]
struct Section {
    list_item: bool,
}

#[derive(Debug)]
struct Heading {
    name: String,
    /// 1 to 6 for a Markdown heading, 0 for a bold heading.
    level: usize,
}

/// The sections of a brief by lower-case name: Markdown headings (`## Name`) and bold headings (`**Name:**` or
/// `**Name**:`) at the start of a line. A section holds the lines below it up to the next heading of its level or
/// higher; a bold heading ends every open section. Lines inside fenced code blocks are content, never headings or list
/// items.
fn sections(brief: &str) -> BTreeMap<String, Section> {
    let mut found: BTreeMap<String, Section> = BTreeMap::new();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mark = |found: &mut BTreeMap<String, Section>, stack: &[(String, usize)], list: bool| {
        for (name, _) in stack {
            let section = found.entry(name.clone()).or_default();
            section.list_item |= list;
        }
    };
    for line in lines(brief) {
        if let Some((ch, len)) = fence {
            if closes_fence(line, ch, len) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = opens_fence(line) {
            fence = Some(opened);
            continue;
        }
        if let Some(heading) = heading(line) {
            if heading.level == 0 {
                stack.clear();
            } else {
                while stack
                    .last()
                    .is_some_and(|(_, level)| *level == 0 || *level >= heading.level)
                {
                    stack.pop();
                }
            }
            found.entry(heading.name.clone()).or_default();
            stack.push((heading.name, heading.level));
            continue;
        }
        if stack.is_empty() {
            continue;
        }
        if !trim_text(line).is_empty() {
            mark(&mut found, &stack, is_list_item(line));
        }
    }
    found
}

/// Splits on any line break: `\r\n`, `\n` or `\r`.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .flat_map(|l| l.strip_suffix('\r').unwrap_or(l).split('\r'))
}

fn trim_blank(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

fn opens_fence(line: &str) -> Option<(char, usize)> {
    let rest = trim_blank(line);
    let ch = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = rest.chars().take_while(|c| *c == ch).count();
    (len >= 3).then_some((ch, len))
}

fn closes_fence(line: &str, ch: char, len: usize) -> bool {
    let rest = trim_blank(line);
    let run = rest.chars().take_while(|c| *c == ch).count();
    run >= len
        && rest[run * ch.len_utf8()..]
            .trim_matches([' ', '\t'])
            .is_empty()
}

fn is_list_item(line: &str) -> bool {
    let rest = trim_blank(line);
    let after = if let Some(r) = rest.strip_prefix(['-', '*']) {
        r
    } else {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        match rest[digits..].strip_prefix('.') {
            Some(r) if digits > 0 => r,
            _ => return false,
        }
    };
    let text = trim_blank(after);
    text.len() < after.len() && text.chars().next().is_some_and(|c| !c.is_whitespace())
}

fn heading(line: &str) -> Option<Heading> {
    let rest = trim_blank(line);
    if rest.starts_with('#') {
        return markdown_heading(rest);
    }
    bold_heading(rest)
}

fn markdown_heading(rest: &str) -> Option<Heading> {
    let level = rest.chars().take_while(|c| *c == '#').count();
    if level > 6 {
        return None;
    }
    let after = &rest[level..];
    let text = trim_blank(after);
    if text.len() == after.len() {
        return None;
    }
    let mut raw = text.trim_end_matches([' ', '\t']);
    if raw.is_empty() {
        return None;
    }
    // A closing run of `#` after a blank goes.
    let without = raw.trim_end_matches('#');
    if without.len() < raw.len() && without.ends_with([' ', '\t']) {
        raw = without;
    }
    let raw = trim_text(raw);
    if raw.is_empty() {
        return None;
    }
    let name = normalize(raw.split_once(':').map_or(raw, |(name, _)| name));
    (!name.is_empty()).then_some(Heading { name, level })
}

fn bold_heading(rest: &str) -> Option<Heading> {
    let body = rest.strip_prefix("**")?;
    let star = body.find('*')?;
    let (name, after) = if body[..star].ends_with(':') && body[star..].starts_with("**") {
        (&body[..star - 1], &body[star + 2..])
    } else if body[star..].starts_with("**:") {
        (&body[..star], &body[star + 3..])
    } else {
        return None;
    };
    if name.is_empty() {
        return None;
    }
    let inline = trim_blank(after);
    if inline.len() == after.len() && !inline.is_empty() {
        return None;
    }
    let name = normalize(name);
    (!name.is_empty()).then_some(Heading { name, level: 0 })
}

fn normalize(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

    fn objective() -> TaskObjective {
        crate::objective::review("tests", "Review the tests.")
    }
    fn code(result: Result<(), Refusal>) -> &'static str {
        result.expect_err("refused").code
    }

    #[test]
    fn a_complete_brief_with_a_checklist_leaves_backlog() {
        assert!(assert_leaves_backlog(READY, Some(&[objective()])).is_ok());
        assert!(readiness(READY, Some(&[objective()])).ready);
    }

    #[test]
    fn markdown_headings_count_as_sections() {
        let brief = "## Problem\n1. Broken.\n## Expected outcome\n* Works.\n### Guardrails: hold\n- Must hold: this.";
        assert!(assert_leaves_backlog(brief, Some(&[objective()])).is_ok());
        let bold_after = "**Problem**:\n- a\n**Expected Outcome**:\n- b\n**GUARDRAILS:**\n- c";
        assert!(assert_leaves_backlog(bold_after, Some(&[objective()])).is_ok());
    }

    #[test]
    fn a_missing_section_or_list_item_is_a_brief_issue() {
        let refusal = assert_leaves_backlog("**Problem:**\nJust text.", Some(&[objective()]))
            .expect_err("refused");
        assert_eq!(refusal.code, "tasks.brief_invalid");
        let issues = refusal.details.unwrap()["issues"].clone();
        assert_eq!(
            issues,
            json!([
                "Task brief section Problem must contain at least one bullet (- / *) or numbered (1. ) list item.",
                "Task brief is missing required section: Expected outcome (use **Expected outcome:** or ## Expected outcome with at least one bullet or numbered list item).",
                "Task brief is missing required section: Guardrails (use **Guardrails:** or ## Guardrails with at least one bullet or numbered list item).",
            ])
        );
    }

    #[test]
    fn an_owner_marker_blocks_the_move() {
        let brief = format!("{READY}\n- <owner: Nick> decide this");
        assert_eq!(
            code(assert_leaves_backlog(&brief, Some(&[objective()]))),
            "tasks.brief_invalid"
        );
    }

    #[test]
    fn list_items_inside_a_code_fence_do_not_count() {
        let brief = "**Problem:**\n```\n- not a list item\n```\n**Expected outcome:**\n- b\n**Guardrails:**\n- c";
        assert_eq!(
            code(assert_leaves_backlog(brief, Some(&[objective()]))),
            "tasks.brief_invalid"
        );
    }
    #[test]
    fn heading_forms() {
        assert_eq!(
            heading("  ## Expected   Outcome ##").unwrap().name,
            "expected outcome"
        );
        assert!(heading("####### Seven").is_none());
        assert!(heading("##NoSpace").is_none());
        assert!(heading("**Problem:**glued").is_none());
        let colon_inside = heading("**A: b:**").unwrap();
        assert_eq!(colon_inside.name, "a: b");
        assert!(is_list_item("  10. ten"));
        assert!(!is_list_item("-no space"));
        assert!(!is_list_item("- "));
    }
}
