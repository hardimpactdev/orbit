//! The todo brief contract: the one mechanical rule for a task that leaves `backlog`, for a subtask added or changed
//! while its task is out of `backlog`, and for the `todo_readiness` a `backlog` task shows.
//!
//! A task leaves `backlog` with deliverables of its own, or with two or more subtasks that each have deliverables;
//! never with one subtask. Its brief has `Problem`, `Expected outcome` and `Guardrails` sections (bold `**Name:**` or a
//! Markdown heading), each with a list item, and no unresolved `<Owner:` marker. Each subtask brief has a non-empty
//! `Slice` section and no `<Owner:` marker. A `command` deliverable on the task, or on every open subtask, proves the
//! work, unless the task brief has a `Proof` section with a list item.

use std::collections::BTreeMap;

use orbit_extension::Refusal;
use serde::Serialize;
use serde_json::json;

use crate::deliverable::{Deliverable, Kind};

/// The template a refusal returns, so a caller can fix a brief in one retry.
pub(crate) const REQUIRED_TEMPLATE: &str = "**Problem:**\n- What is broken or needed, with evidence.\n\n**Expected outcome:**\n- Observable result when done.\n\n**Guardrails:**\n- Decided: key choice. Must hold: invariant. Out of scope: exclusions.\n\nOptional **Proof:** (when no command deliverable is possible):\n- Manual verification steps.\n\nSubtask briefs (2+ subtasks): **Slice:** One-line scope of this subtask.";

const REQUIRED_SECTIONS: [(&str, &str); 3] = [
    ("problem", "Problem"),
    ("expected outcome", "Expected outcome"),
    ("guardrails", "Guardrails"),
];

/// One subtask as the contract reads it.
#[derive(Debug, Clone)]
pub(crate) struct SubtaskBrief<'a> {
    /// How an issue names the subtask, such as `#12 "Add the table"`.
    pub label: String,
    pub brief: &'a str,
    pub deliverables: &'a [Deliverable],
    /// Whether the subtask still counts: not completed and not cancelled.
    pub open: bool,
}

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

/// Refuses unless a task can leave `backlog`: its shape first, then its briefs, then its proof.
///
/// `own` is the task's own deliverables (`None` when it has none of its own); `subtasks` are in position order.
pub(crate) fn assert_leaves_backlog(
    brief: &str,
    own: Option<&[Deliverable]>,
    subtasks: &[SubtaskBrief<'_>],
) -> Result<(), Refusal> {
    assert_shape(own, subtasks)?;
    let open: Vec<_> = subtasks.iter().filter(|s| s.open).collect();
    let mut issues = group_brief_issues(brief);
    if own.is_none() {
        for subtask in &open {
            issues.extend(subtask_brief_issues(&subtask.label, subtask.brief));
        }
    }
    if !issues.is_empty() {
        return Err(brief_invalid(&issues));
    }
    if has_proof(brief) {
        return Ok(());
    }
    if let Some(own) = own {
        if !has_command(own) {
            return Err(command_required(
                "A task leaving backlog needs at least one command deliverable, unless the task brief includes a non-empty Proof section with a list item.",
                &[
                    "Task deliverables include no command deliverable and the task brief has no Proof section with a list item."
                        .to_owned(),
                ],
                &[],
            ));
        }
        return Ok(());
    }
    let missing: Vec<&str> = open
        .iter()
        .filter(|s| !has_command(s.deliverables))
        .map(|s| s.label.as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(command_required(
        "Every subtask needs at least one command deliverable before leaving backlog, unless the task brief includes a non-empty Proof section with a list item.",
        &missing
            .iter()
            .map(|label| format!("Subtask {label} has no command deliverable and the task brief has no Proof section with a list item."))
            .collect::<Vec<_>>(),
        &missing,
    ))
}

/// Every readiness check of a `backlog` task, in the order [`assert_leaves_backlog`] runs them, so `ready` means the
/// move to `todo` passes.
pub(crate) fn readiness(
    brief: &str,
    own: Option<&[Deliverable]>,
    subtasks: &[SubtaskBrief<'_>],
) -> Readiness {
    let mut issues = Vec::new();
    if let Err(refusal) = assert_shape(own, subtasks) {
        let message = match refusal
            .details
            .as_ref()
            .and_then(|d| d["subtasks"].as_str())
        {
            Some(missing) => format!("{} Missing: {missing}.", refusal.message),
            None => refusal.message,
        };
        issues.push(Issue {
            code: refusal.code,
            message,
        });
    }
    let open: Vec<_> = subtasks.iter().filter(|s| s.open).collect();
    let mut brief_issues = group_brief_issues(brief);
    if own.is_none() && subtasks.len() >= 2 {
        for subtask in &open {
            brief_issues.extend(subtask_brief_issues(&subtask.label, subtask.brief));
        }
    }
    issues.extend(brief_issues.into_iter().map(|message| Issue {
        code: "tasks.brief_invalid",
        message,
    }));
    if !has_proof(brief) {
        match own {
            Some(own) if !own.is_empty() && !has_command(own) => issues.push(Issue {
                code: "tasks.command_deliverable_required",
                message: "Task deliverables include no command deliverable and the task brief has no Proof section with a list item.".to_owned(),
            }),
            Some(_) => {}
            None => {
                for subtask in &open {
                    if !subtask.deliverables.is_empty() && !has_command(subtask.deliverables) {
                        issues.push(Issue {
                            code: "tasks.command_deliverable_required",
                            message: format!(
                                "Subtask {} has no command deliverable and the task brief has no Proof section with a list item.",
                                subtask.label
                            ),
                        });
                    }
                }
            }
        }
    }
    Readiness {
        ready: issues.is_empty(),
        issues,
    }
}

/// Refuses a subtask added to a task that has left `backlog` unless it has deliverables, a `Slice` and the proof.
pub(crate) fn assert_added_subtask(
    task_brief: &str,
    label: &str,
    brief: &str,
    deliverables: &[Deliverable],
) -> Result<(), Refusal> {
    if deliverables.is_empty() {
        return Err(deliverables_required());
    }
    assert_subtask_brief(label, brief)?;
    assert_subtask_deliverables(task_brief, Some(label), deliverables)
}

/// Refuses a subtask brief without a non-empty `Slice` section or with an `<Owner:` marker.
pub(crate) fn assert_subtask_brief(label: &str, brief: &str) -> Result<(), Refusal> {
    let issues = subtask_brief_issues(label, brief);
    if issues.is_empty() {
        Ok(())
    } else {
        Err(brief_invalid(&issues))
    }
}

/// Refuses an empty deliverable list, or one with no `command` deliverable while the task brief has no `Proof`, for a
/// subtask (`label`) or a task's own deliverables (`None`) outside `backlog`.
pub(crate) fn assert_subtask_deliverables(
    task_brief: &str,
    label: Option<&str>,
    deliverables: &[Deliverable],
) -> Result<(), Refusal> {
    if deliverables.is_empty() {
        return Err(deliverables_required());
    }
    if has_proof(task_brief) || has_command(deliverables) {
        return Ok(());
    }
    Err(match label {
        None => command_required(
            "A task outside backlog needs at least one command deliverable, unless the task brief includes a non-empty Proof section with a list item.",
            &[
                "Task deliverables include no command deliverable and the task brief has no Proof section with a list item."
                    .to_owned(),
            ],
            &[],
        ),
        Some(label) => command_required(
            "A subtask of a task outside backlog needs at least one command deliverable, unless the task brief includes a non-empty Proof section with a list item.",
            &[format!(
                "Subtask {label} has no command deliverable and the task brief has no Proof section with a list item."
            )],
            &[label],
        ),
    })
}

fn assert_shape(own: Option<&[Deliverable]>, subtasks: &[SubtaskBrief<'_>]) -> Result<(), Refusal> {
    if let Some(own) = own {
        if own.is_empty() {
            return Err(Refusal::new(
                422,
                "tasks.subtask_deliverables_missing",
                "A task leaves backlog with at least one deliverable of its own, or with at least two subtasks that each have deliverables.",
            ));
        }
        return Ok(());
    }
    match subtasks.len() {
        0 => return Err(no_subtasks()),
        1 => return Err(one_subtask()),
        _ => {}
    }
    let open: Vec<_> = subtasks.iter().filter(|s| s.open).collect();
    if open.is_empty() {
        return Err(Refusal::new(
            422,
            "tasks.no_open_subtasks",
            "A task needs at least one open subtask before moving to todo.",
        ));
    }
    let missing: Vec<&str> = open
        .iter()
        .filter(|s| s.deliverables.is_empty())
        .map(|s| s.label.as_str())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Refusal::new(
            422,
            "tasks.subtask_deliverables_missing",
            "Every subtask needs at least one deliverable before the task moves to todo.",
        )
        .with_details(json!({"subtasks": missing.join(", ")})))
    }
}

/// 422 `tasks.no_subtasks`: a task leaves `backlog` with deliverables of its own or two or more subtasks.
pub(crate) fn no_subtasks() -> Refusal {
    Refusal::new(
        422,
        "tasks.no_subtasks",
        "A task leaves backlog with its own deliverables, or with at least two subtasks that each have deliverables.",
    )
}

/// 422 `tasks.one_subtask`: a task never leaves `backlog` with exactly one subtask.
pub(crate) fn one_subtask() -> Refusal {
    Refusal::new(
        422,
        "tasks.one_subtask",
        "A task leaves backlog with no subtask or with at least two. Fold the one subtask into the task: give the task its deliverables and no subtask.",
    )
}

/// 422 `tasks.subtask_deliverables_missing`: work outside `backlog` always has deliverables.
pub(crate) fn deliverables_required() -> Refusal {
    Refusal::new(
        422,
        "tasks.subtask_deliverables_missing",
        "Work of a task outside backlog needs at least one deliverable.",
    )
}

fn brief_invalid(issues: &[String]) -> Refusal {
    Refusal::new(
        422,
        "tasks.brief_invalid",
        "The task brief does not meet the todo brief contract.",
    )
    .with_details(json!({"issues": issues, "required_template": REQUIRED_TEMPLATE}))
}

fn command_required(message: &str, issues: &[String], subtasks: &[&str]) -> Refusal {
    let mut details = json!({"issues": issues, "required_template": REQUIRED_TEMPLATE});
    if !subtasks.is_empty() {
        details["subtasks"] = json!(subtasks.join(", "));
    }
    Refusal::new(422, "tasks.command_deliverable_required", message).with_details(details)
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

fn subtask_brief_issues(label: &str, brief: &str) -> Vec<String> {
    let sections = sections(brief);
    let mut issues = Vec::new();
    if !sections.get("slice").is_some_and(|s| s.content) {
        issues.push(format!(
            "Subtask {label} brief must include a non-empty Slice section (**Slice:** or ## Slice)."
        ));
    }
    if has_owner_marker(brief) {
        issues.push(format!(
            "Subtask {label} brief contains an unresolved <Owner: question marker."
        ));
    }
    issues
}

fn has_proof(brief: &str) -> bool {
    sections(brief).get("proof").is_some_and(|s| s.list_item)
}

fn has_owner_marker(brief: &str) -> bool {
    brief.to_lowercase().contains("<owner:")
}

fn has_command(deliverables: &[Deliverable]) -> bool {
    deliverables.iter().any(|d| d.kind() == Kind::Command)
}

#[derive(Debug, Default, Clone, Copy)]
struct Section {
    content: bool,
    list_item: bool,
}

#[derive(Debug)]
struct Heading {
    name: String,
    inline: String,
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
            section.content = true;
            section.list_item |= list;
        }
    };
    for line in lines(brief) {
        if let Some((ch, len)) = fence {
            if closes_fence(line, ch, len) {
                fence = None;
            } else if !php_trim(line).is_empty() {
                mark(&mut found, &stack, false);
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
            if !heading.inline.is_empty() {
                mark(&mut found, &stack, false);
            }
            continue;
        }
        if stack.is_empty() {
            continue;
        }
        if !php_trim(line).is_empty() {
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

/// PHP's `trim`: spaces, tabs, line breaks, NUL and vertical tabs.
fn php_trim(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0B'])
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
    let raw = php_trim(raw);
    if raw.is_empty() {
        return None;
    }
    let (name, inline) = match raw.split_once(':') {
        Some((name, inline)) => (normalize(name), php_trim(inline).to_owned()),
        None => (normalize(raw), String::new()),
    };
    (!name.is_empty()).then_some(Heading {
        name,
        inline,
        level,
    })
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
    (!name.is_empty()).then(|| Heading {
        name,
        inline: php_trim(inline).to_owned(),
        level: 0,
    })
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

    fn command() -> Deliverable {
        Deliverable::parse_list(&json!([{"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"}]))
            .unwrap()
            .remove(0)
    }

    fn review() -> Deliverable {
        Deliverable::parse_list(
            &json!([{"id": "look", "type": "review", "description": "Looks right."}]),
        )
        .unwrap()
        .remove(0)
    }

    fn subtask<'a>(
        label: &str,
        brief: &'a str,
        deliverables: &'a [Deliverable],
    ) -> SubtaskBrief<'a> {
        SubtaskBrief {
            label: label.to_owned(),
            brief,
            deliverables,
            open: true,
        }
    }

    fn code(result: Result<(), Refusal>) -> &'static str {
        result.expect_err("refused").code
    }

    #[test]
    fn a_complete_brief_with_a_command_deliverable_leaves_backlog() {
        assert!(assert_leaves_backlog(READY, Some(&[command()]), &[]).is_ok());
        assert!(readiness(READY, Some(&[command()]), &[]).ready);
    }

    #[test]
    fn markdown_headings_count_as_sections() {
        let brief = "## Problem\n1. Broken.\n## Expected outcome\n* Works.\n### Guardrails: hold\n- Must hold: this.";
        assert!(assert_leaves_backlog(brief, Some(&[command()]), &[]).is_ok());
        let bold_after = "**Problem**:\n- a\n**Expected Outcome**:\n- b\n**GUARDRAILS:**\n- c";
        assert!(assert_leaves_backlog(bold_after, Some(&[command()]), &[]).is_ok());
    }

    #[test]
    fn a_missing_section_or_list_item_is_a_brief_issue() {
        let refusal = assert_leaves_backlog("**Problem:**\nJust text.", Some(&[command()]), &[])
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
            code(assert_leaves_backlog(&brief, Some(&[command()]), &[])),
            "tasks.brief_invalid"
        );
    }

    #[test]
    fn list_items_inside_a_code_fence_do_not_count() {
        let brief = "**Problem:**\n```\n- not a list item\n```\n**Expected outcome:**\n- b\n**Guardrails:**\n- c";
        assert_eq!(
            code(assert_leaves_backlog(brief, Some(&[command()]), &[])),
            "tasks.brief_invalid"
        );
        // A heading inside a fence is content, not a section.
        let fenced = format!("{READY}\n~~~\n**Proof:**\n- inside\n~~~");
        assert_eq!(
            code(assert_leaves_backlog(&fenced, Some(&[review()]), &[])),
            "tasks.command_deliverable_required"
        );
    }

    #[test]
    fn a_command_deliverable_is_needed_unless_a_proof_section_has_a_list_item() {
        assert_eq!(
            code(assert_leaves_backlog(READY, Some(&[review()]), &[])),
            "tasks.command_deliverable_required"
        );
        let proof = format!("{READY}\n\n**Proof:**\n- Open the page and look.");
        assert!(assert_leaves_backlog(&proof, Some(&[review()]), &[]).is_ok());
        let empty_proof = format!("{READY}\n\n**Proof:** open it");
        assert_eq!(
            code(assert_leaves_backlog(&empty_proof, Some(&[review()]), &[])),
            "tasks.command_deliverable_required"
        );
    }

    #[test]
    fn the_shape_is_checked_first() {
        assert_eq!(
            code(assert_leaves_backlog("", None, &[])),
            "tasks.no_subtasks"
        );
        assert_eq!(
            code(assert_leaves_backlog("", Some(&[]), &[])),
            "tasks.subtask_deliverables_missing"
        );
        let d = [command()];
        let one = [subtask("#1 \"a\"", "**Slice:** a", &d)];
        assert_eq!(
            code(assert_leaves_backlog(READY, None, &one)),
            "tasks.one_subtask"
        );
        let missing = [
            subtask("#1 \"a\"", "**Slice:** a", &d),
            subtask("#2 \"b\"", "**Slice:** b", &[]),
        ];
        let refusal = assert_leaves_backlog(READY, None, &missing).expect_err("refused");
        assert_eq!(refusal.code, "tasks.subtask_deliverables_missing");
        assert_eq!(refusal.details.unwrap()["subtasks"], "#2 \"b\"");
    }

    #[test]
    fn each_open_subtask_needs_a_slice_and_a_command() {
        let (c, r) = ([command()], [review()]);
        let good = [
            subtask("#1 \"a\"", "**Slice:** a", &c),
            subtask("#2 \"b\"", "## Slice\nb", &c),
        ];
        assert!(assert_leaves_backlog(READY, None, &good).is_ok());
        let no_slice = [
            subtask("#1 \"a\"", "**Slice:** a", &c),
            subtask("#2 \"b\"", "**Slice:**", &c),
        ];
        assert_eq!(
            code(assert_leaves_backlog(READY, None, &no_slice)),
            "tasks.brief_invalid"
        );
        let no_command = [
            subtask("#1 \"a\"", "**Slice:** a", &c),
            subtask("#2 \"b\"", "**Slice:** b", &r),
        ];
        let refusal = assert_leaves_backlog(READY, None, &no_command).expect_err("refused");
        assert_eq!(refusal.code, "tasks.command_deliverable_required");
        assert_eq!(refusal.details.unwrap()["subtasks"], "#2 \"b\"");
        // A completed or cancelled subtask no longer counts.
        let mut closed = no_command.clone();
        closed[1].open = false;
        assert!(assert_leaves_backlog(READY, None, &closed).is_ok());
    }

    #[test]
    fn readiness_lists_every_issue_with_its_code() {
        let r = [review()];
        let subtasks = [
            subtask("#1 \"a\"", "no slice", &r),
            subtask("#2 \"b\"", "**Slice:** b", &[]),
        ];
        let readiness = readiness("**Problem:**\n- a", None, &subtasks);
        assert!(!readiness.ready);
        let codes: Vec<_> = readiness.issues.iter().map(|i| i.code).collect();
        assert_eq!(
            codes,
            [
                "tasks.subtask_deliverables_missing",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.command_deliverable_required",
            ]
        );
        assert!(readiness.issues[0].message.ends_with("Missing: #2 \"b\"."));
    }

    #[test]
    fn an_added_subtask_outside_backlog_needs_deliverables_a_slice_and_a_command() {
        assert_eq!(
            code(assert_added_subtask(READY, "\"a\"", "**Slice:** a", &[])),
            "tasks.subtask_deliverables_missing"
        );
        assert_eq!(
            code(assert_added_subtask(READY, "\"a\"", "none", &[command()])),
            "tasks.brief_invalid"
        );
        assert_eq!(
            code(assert_added_subtask(
                READY,
                "\"a\"",
                "**Slice:** a",
                &[review()]
            )),
            "tasks.command_deliverable_required"
        );
        assert!(assert_added_subtask(READY, "\"a\"", "**Slice:** a", &[command()]).is_ok());
    }

    #[test]
    fn heading_forms() {
        assert_eq!(
            heading("  ## Expected   Outcome ##").unwrap().name,
            "expected outcome"
        );
        assert!(heading("####### Seven").is_none());
        assert!(heading("##NoSpace").is_none());
        assert_eq!(heading("**Slice:** one line").unwrap().inline, "one line");
        assert!(heading("**Slice:**glued").is_none());
        let colon_inside = heading("**A: b:**").unwrap();
        assert_eq!(colon_inside.name, "a: b");
        assert!(is_list_item("  10. ten"));
        assert!(!is_list_item("-no space"));
        assert!(!is_list_item("- "));
    }
}
