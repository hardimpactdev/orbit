//! Thread tools: launch, list, read, search, send, wait, interrupt, update, pending requests.

use std::time::Duration;

use conn_contract::{OrchestrationV2LinkedSender, ThreadId, from_json};
use conn_engine::{
    EngineError, ThreadReadPage, ThreadReadQuery, ThreadReadSelection, ThreadReadView,
};
use serde_json::{Value, json};

use super::{
    Args, Cx, TaskRefusal, ToolError, ToolResult, bool_arg, fail, interaction_rank, internal,
    projects, runtime_rank, str_arg, u64_arg,
};
use crate::{Caller, ClientCaller, time::now_iso, view};

const DEFAULT_LIST_LIMIT: usize = 10;
const DEFAULT_READ_LIMIT: usize = 10;
const DEFAULT_RUN_LIMIT: usize = 10;
const DEFAULT_ITEM_MAX_CHARS: usize = 500;
/// A read result stays within this many bytes of JSON; later items wait for the next page.
/// Claude Code saves MCP results over about 25k tokens to a file. Bytes, not characters: CJK
/// text runs near one token per character (`THREAD_READ_RESULT_MAX_BYTES`).
const READ_RESULT_MAX_BYTES: usize = 30_000;
const DEFAULT_WAIT_MS: u64 = 10 * 60 * 1000;
pub(super) const MAX_WAIT_MS: u64 = 60 * 60 * 1000;

fn thread_id(args: &Args) -> &str {
    str_arg(args, "threadId").unwrap_or_default()
}

/// `threadId` and its projection, also in a thread chip's form:
/// `t3-context://v1/thread/thread_<id>` names the thread `<id>`
/// (`toKindScopedComposerContextId`). An id that is a thread here stays as given.
async fn chip_thread(cx: &Cx<'_>, args: &Args) -> Result<(String, Value), ToolError> {
    let id = thread_id(args);
    let found = cx.projection(id).await;
    if let Some(bare) = id.strip_prefix("thread_").filter(|bare| !bare.is_empty())
        && matches!(
            found,
            Err(ToolError::Failure {
                code: "thread_not_found",
                ..
            })
        )
        && let Ok(projection) = cx.projection(bare).await
    {
        return Ok((bare.to_owned(), projection));
    }
    Ok((id.to_owned(), found?))
}

/// Accept the parent named by the authenticated peer, without starting another turn.
pub(super) async fn accept_attachment(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let sender = match cx.caller {
        Caller::Client(c) if c.names_remote_thread() => c.sender_thread.as_ref(),
        _ => None,
    }
    .ok_or_else(|| fail("capability_denied", "A linked parent thread is required."))?;
    let (id, _) = chip_thread(cx, args).await?;
    cx.writes_threads(&[Some(&id)]).await?;
    let command = json!({
        "type":"delegated_task.remote.attach_parent",
        "threadId": id, "commandId":conn_support::uuid_v4(),
        "delegatedFrom":{"threadId":sender.thread_id, "environmentId":sender.environment_id, "title":sender.title},
    });
    let service = cx.service.clone();
    let child = id.clone();
    // Complete the downgrade even if the peer disconnects after the database commit.
    tokio::spawn(async move {
        let _serial = service.membership.lock().await;
        service.config.engine.remote_task(command).await?;
        service.lock_credentials().mark_subagent(&child);
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| internal(e.to_string()))?
    .map_err(|e| fail("orchestration_error", e))?;
    let projection = cx.projection(&id).await?;
    Ok(
        json!({"thread": view::thread_detail(cx.config(), cx.caller, &projection, &now_iso(), view::Page::First)}),
    )
}

/// The thread a tool acts on: `threadId`, or the caller's own thread.
fn target_id<'a>(cx: &'a Cx<'_>, args: &'a Args) -> Result<&'a str, ToolError> {
    str_arg(args, "threadId")
        .or_else(|| cx.caller_thread_id())
        .ok_or_else(|| {
            fail(
                "target_required",
                "Pass threadId: this MCP client is not running inside a Conn thread.",
            )
        })
}

pub(super) async fn list(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let all = bool_arg(args, "allProjects") == Some(true);
    let own = cx.caller_projection().await?;
    let project_id: Option<String> = if all {
        None
    } else if let Some(id) = str_arg(args, "projectId") {
        Some(id.to_owned())
    } else if let Some(own) = &own {
        own["thread"]["projectId"].as_str().map(str::to_owned)
    } else {
        return Err(fail(
            "target_required",
            "Pass projectId, or allProjects: true for every project. This MCP client is not running inside a Conn thread.",
        ));
    };
    let shell = cx.shell().await?;
    if let (Some(id), Some(_)) = (&project_id, str_arg(args, "projectId"))
        && !shell["projects"]
            .as_array()
            .is_some_and(|p| p.iter().any(|p| p["id"] == id.as_str()))
    {
        return Err(fail("invalid_request", "The project was not found."));
    }
    let now = now_iso();
    let statuses: Vec<&str> = args
        .get("statuses")
        .and_then(Value::as_array)
        .map(|s| s.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let title = str_arg(args, "titleContains").map(str::to_lowercase);
    let include_subagents = bool_arg(args, "includeSubagents") != Some(false);
    let mut threads: Vec<&Value> = shell["threads"]
        .as_array()
        .map(|t| t.iter().collect())
        .unwrap_or_default();
    threads.retain(|t| {
        project_id.as_deref().is_none_or(|id| t["projectId"] == id)
            && (include_subagents || t["lineage"]["relationshipToParent"] != "subagent")
            && (statuses.is_empty()
                || view::listed_status(t)
                    .as_str()
                    .is_some_and(|s| statuses.contains(&s)))
            && bool_arg(args, "settled").is_none_or(|want| view::is_settled(t) == want)
            && bool_arg(args, "snoozed").is_none_or(|want| view::is_snoozed(t, &now) == want)
            && title.as_deref().is_none_or(|needle| {
                t["title"]
                    .as_str()
                    .is_some_and(|title| title.to_lowercase().contains(needle))
            })
    });
    // Newest first.
    threads.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
    let cursor = u64_arg(args, "cursor").unwrap_or(0) as usize;
    // `clampedPositiveInt(100)`: a larger limit is clamped, not refused.
    let limit = u64_arg(args, "limit").map_or(DEFAULT_LIST_LIMIT, |l| l.min(100) as usize);
    let page: Vec<Value> = threads
        .iter()
        .skip(cursor)
        .take(limit)
        .map(|t| view::list_item(cx.config(), cx.caller, t, &now))
        .collect();
    let end = cursor + page.len();
    Ok(json!({
        "projectId": project_id,
        "currentThreadId": cx.caller_thread_id(),
        "threads": page,
        "nextCursor": if end < threads.len() { json!(end) } else { Value::Null },
        "total": threads.len(),
    }))
}

async fn read_thread_page(
    cx: &Cx<'_>,
    thread_id: &str,
    query: &ThreadReadQuery,
) -> Result<ThreadReadPage, ToolError> {
    match cx
        .engine()
        .thread_read(ThreadId::from(thread_id), query.clone())
        .await
    {
        Ok(Some(page)) => Ok(page),
        Ok(None) | Err(EngineError::Rejected(_)) => Err(fail(
            "thread_not_found",
            format!("Thread {thread_id} is no longer available."),
        )),
        Err(EngineError::Internal(message)) => Err(internal(message)),
    }
}

/// Bounded read of `threadId` with the same `thread_<id>` chip fallback as [`chip_thread`].
async fn chip_thread_read(
    cx: &Cx<'_>,
    args: &Args,
    query: &ThreadReadQuery,
) -> Result<ThreadReadPage, ToolError> {
    let id = thread_id(args);
    let found = read_thread_page(cx, id, query).await;
    if let Some(bare) = id.strip_prefix("thread_").filter(|bare| !bare.is_empty())
        && matches!(
            found,
            Err(ToolError::Failure {
                code: "thread_not_found",
                ..
            })
        )
        && let Ok(page) = read_thread_page(cx, bare, query).await
    {
        return Ok(page);
    }
    found
}

pub(super) async fn read(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let view_name = str_arg(args, "view").unwrap_or("messages");
    let limit = u64_arg(args, "limit").map_or(DEFAULT_READ_LIMIT, |l| l.min(100) as usize);
    let max_chars =
        u64_arg(args, "maxCharsPerItem").map_or(DEFAULT_ITEM_MAX_CHARS, |m| m.min(20_000) as usize);
    let run_limit = u64_arg(args, "runLimit").map_or(DEFAULT_RUN_LIMIT, |r| r.min(50) as usize);
    let after = args.get("afterPosition").and_then(Value::as_i64);
    let before = u64_arg(args, "beforePosition");
    let item_id = str_arg(args, "itemId");
    // Thread callers read newest first; clients (the CLI, Swamp) page forward from the start.
    let newest_first = before.is_some()
        || (after.is_none() && item_id.is_none() && cx.caller_thread_id().is_some());
    let selection = if let Some(item) = item_id {
        ThreadReadSelection::ItemId(item.to_owned())
    } else if newest_first {
        ThreadReadSelection::NewestFirst {
            after,
            before,
            limit,
        }
    } else {
        ThreadReadSelection::OldestFirst {
            after: after.unwrap_or(-1),
            limit,
        }
    };
    let query = ThreadReadQuery {
        view: if view_name == "activity" {
            ThreadReadView::Activity
        } else {
            ThreadReadView::Messages
        },
        selection,
        run_limit,
    };
    let page = chip_thread_read(cx, args, &query).await?;
    let offset = if item_id.is_some() {
        u64_arg(args, "textOffset").unwrap_or(0) as usize
    } else {
        0
    };
    let page_kind = if after.is_none() && before.is_none() && item_id.is_none() {
        view::Page::First
    } else {
        view::Page::Later
    };
    let thread =
        view::thread_detail_from_read(cx.config(), cx.caller, &page, &now_iso(), page_kind);
    // Format items, enforce the byte budget and drop the materialized page off the reactor.
    tokio::task::spawn_blocking(move || {
        let recent_runs: Vec<Value> = page
            .recent_runs
            .iter()
            .map(|run| view::thread_run(&page.provider_turns, run))
            .collect();
        let row_refs: Vec<&Value> = page.rows.iter().collect();
        let total = row_refs.len();
        let (items, start) = items_within_budget(
            &json!({"thread": thread, "recentRuns": recent_runs}),
            &row_refs,
            &page.messages,
            max_chars,
            offset,
            newest_first,
        );
        let mut has_more = page.has_more;
        if !newest_first && items.len() < total {
            has_more = true;
        }
        let earlier = (page.has_earlier || start > 0)
            .then(|| items.first().map(|i| i["position"].clone()))
            .flatten();
        let result = json!({
            "thread": thread,
            "recentRuns": recent_runs,
            "nextPosition": items.last().map_or(Value::Null, |i| i["position"].clone()),
            "hasMore": has_more,
            "earlierPosition": earlier,
            "items": items,
        });
        drop(page);
        result
    })
    .await
    .map_err(|e| internal(e.to_string()))
}

/// `timelineItemsWithinBudget`: the items, taken from the end the caller pages toward, whose
/// result fits `READ_RESULT_MAX_BYTES`, and the index of the first one kept. The result is
/// never empty for a page with rows: an oversized first item is cut to fit.
fn items_within_budget(
    envelope: &Value,
    rows: &[&Value],
    messages: &[Value],
    max_chars: usize,
    offset: usize,
    newest_first: bool,
) -> (Vec<Value>, usize) {
    let mut empty = envelope.clone();
    empty["nextPosition"] = Value::Null;
    empty["hasMore"] = json!(false);
    empty["earlierPosition"] = Value::Null;
    empty["items"] = json!([]);
    // An oversized envelope (a huge thread title, say) must not starve the items.
    let budget = READ_RESULT_MAX_BYTES
        .saturating_sub(view::json_bytes(&empty))
        .max(READ_RESULT_MAX_BYTES / 2);
    let ordered: Vec<&Value> = if newest_first {
        rows.iter().rev().copied().collect()
    } else {
        rows.to_vec()
    };
    let mut items: Vec<Value> = Vec::new();
    let mut bytes = 0;
    for row in ordered {
        let item = view::timeline_item(row, messages, max_chars, offset);
        bytes += view::json_bytes(&item) + usize::from(!items.is_empty());
        if bytes <= budget {
            items.push(item);
            continue;
        }
        if items.is_empty() {
            items.push(view::timeline_item_within(
                row, messages, max_chars, offset, budget,
            ));
        }
        break;
    }
    if newest_first {
        items.reverse();
        let start = rows.len().saturating_sub(items.len());
        (items, start)
    } else {
        (items, 0)
    }
}

/// `searchThreads` (`ThreadSearch.ts`): title hits first, then message hits from the
/// engine's index (one per thread, outside the title hits), with a fifth of the slots kept
/// for messages. Candidates are the project's active, listed threads.
pub(super) async fn search(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let raw = str_arg(args, "query").unwrap_or_default().trim();
    // `OrchestrationSearchThreadsInput.query`: trimmed, 2 to 200 UTF-16 units.
    let length = raw.encode_utf16().count();
    if length < 2 {
        return Err(ToolError::InvalidParams(
            "Expected a value with a length of at least 2\n  at [\"query\"]".into(),
        ));
    }
    if length > SEARCH_QUERY_MAX_LENGTH {
        return Err(ToolError::InvalidParams(format!(
            "Expected a value with a length of at most {SEARCH_QUERY_MAX_LENGTH}\n  at [\"query\"]"
        )));
    }
    // Fields and the query fold the same way (`foldSearchQuery`): quotes around a pasted query
    // go, and case and accents do not count.
    let query = conn_engine::fold_search_query(raw);
    let limit = u64_arg(args, "limit").map_or(SEARCH_DEFAULT_LIMIT, |l| l as usize);
    let own = cx.caller_projection().await?;
    let project_id = str_arg(args, "projectId").map(str::to_owned).or_else(|| {
        own.as_ref()
            .and_then(|p| p["thread"]["projectId"].as_str().map(str::to_owned))
    });
    let shell = cx.shell().await?;
    let live_projects: Vec<(&Value, &str)> = shell["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["deletedAt"].is_null())
        .map(|p| (&p["id"], p["title"].as_str().unwrap_or_default()))
        .collect();
    // `titleCandidates`: not deleted or archived, not a subagent or side chat, in a live project.
    let mut candidates: Vec<&Value> = shell["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["deletedAt"].is_null() && t["archivedAt"].is_null())
        .filter(|t| t["lineage"]["relationshipToParent"] != "subagent")
        .filter(|t| t["lineage"]["sideChat"] != true)
        .filter(|t| live_projects.iter().any(|(id, _)| *id == &t["projectId"]))
        .filter(|t| project_id.as_deref().is_none_or(|id| t["projectId"] == id))
        .collect();
    // Like the clients: what the user last wrote, else when the thread began, newest first.
    let activity = |t: &Value| {
        t["latestUserMessageAt"]
            .as_str()
            .or(t["createdAt"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    candidates.sort_by_cached_key(|t| std::cmp::Reverse(activity(t)));
    let mut ranked: Vec<(TitleRank, &Value)> = candidates
        .iter()
        .filter_map(|thread| {
            let project = live_projects
                .iter()
                .find(|(id, _)| *id == &thread["projectId"])
                .map_or("", |(_, title)| *title);
            Some((thread_hit(&query, thread, project)?, *thread))
        })
        .collect();
    // `rankSearchItems` ranks every hit before the limit; the sort is stable, so recency
    // breaks ties within a rank.
    ranked.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
    let title_hits: Vec<&Value> = ranked
        .into_iter()
        .map(|(_, thread)| thread)
        .take(limit)
        .collect();
    let shown: Vec<&Value> = title_hits.iter().map(|t| &t["id"]).collect();
    let mut input = json!({
        "query": raw,
        "limit": SEARCH_MESSAGE_LIMIT,
        "excludedThreadIds": shown,
    });
    if let Some(id) = &project_id {
        input["projectId"] = json!(id);
    }
    let found = cx
        .engine()
        .call("orchestration.searchThreads", input)
        .await
        .map_err(|error| internal(format!("{error:?}")))?;
    let message_hits: Vec<Value> = found["matches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| {
            let thread = candidates.iter().find(|t| t["id"] == hit["threadId"])?;
            Some(search_match(
                cx,
                thread,
                hit["source"].as_str().unwrap_or("assistant"),
                hit["snippet"].as_str().map(str::to_owned),
                Some(hit["messageCreatedAt"].clone()),
            ))
        })
        .collect();
    let message_slots = message_hits.len().min(limit / 5);
    let mut matches: Vec<Value> = title_hits
        .iter()
        .take(limit.saturating_sub(message_slots))
        .map(|thread| search_match(cx, thread, "title", None, None))
        .collect();
    matches.extend(message_hits);
    matches.truncate(limit);
    Ok(json!({ "currentThreadId": cx.caller_thread_id(), "matches": matches }))
}

/// A thread's pull requests as search reads them (`threadSearchPullRequests`): the branch's PR,
/// then the visible linked ones newest first, else the legacy single link. Only the newest three
/// linked PRs match by title.
fn search_pull_requests(thread: &Value) -> Vec<(&Value, Option<&str>)> {
    const SEARCHED_TITLES: usize = 3;
    let mut found: Vec<(&Value, Option<&str>)> = Vec::new();
    if thread["branchPullRequest"].is_object() {
        found.push((&thread["branchPullRequest"], None));
    }
    match thread["pullRequests"].as_array() {
        Some(links) if !links.is_empty() => {
            let updated = |link: &Value| {
                link["snapshot"]["updatedAt"]
                    .as_str()
                    .or(link["linkedAt"].as_str())
                    .and_then(conn_support::time::millis_from_iso)
                    .unwrap_or(0)
            };
            let mut visible: Vec<&Value> = links
                .iter()
                .filter(|link| link["source"] != "stack-dismissed")
                .collect();
            visible.sort_by_key(|link| std::cmp::Reverse(updated(link)));
            found.extend(visible.into_iter().enumerate().map(|(index, link)| {
                let title = (index < SEARCHED_TITLES)
                    .then(|| link["snapshot"]["title"].as_str())
                    .flatten();
                (link, title)
            }));
        }
        _ if thread["linkedPullRequest"].is_object() => {
            found.push((&thread["linkedPullRequest"], None));
        }
        _ => {}
    }
    found
}

/// Whether a folded query finds `thread`, as `scoreThreadSearch` without typos or joined words.
/// Every word must sit in some field (`matchSearchFields`): the title, a PR's `#N` or searched
/// title, the branch, or the project's name. When no word is in the title and the query has
/// several, one field must explain the words left after the project's name (`matchHint`):
/// "lakebed #7483" finds a thread of project Lakebed linked to #7483. Else the whole query may
/// name the thread or a PR (`matchReference`).
fn thread_hit(query: &str, thread: &Value, project_title: &str) -> Option<TitleRank> {
    let pull_requests = search_pull_requests(thread);
    let field_query = thread_field_query(query);
    let branch = searchable_branch(thread["branch"].as_str().unwrap_or_default());
    let title = conn_engine::SearchField::new(thread["title"].as_str().unwrap_or_default());
    let mut others = Vec::new();
    for (link, link_title) in &pull_requests {
        let number = link["number"].as_u64().unwrap_or_default();
        others.push(conn_engine::SearchField::new(&format!("#{number}")));
        others.extend(link_title.map(conn_engine::SearchField::new));
    }
    others.push(conn_engine::SearchField::new(branch));
    others.push(conn_engine::SearchField::new(project_title));
    let Some(in_title) = conn_engine::match_fields(&field_query, &title, &others) else {
        return reference_hit(query, thread, &pull_requests).then_some(TitleRank::Elsewhere);
    };
    if in_title {
        // `matchSearchFields` lifts a title that is the whole query to `WHOLE_NAME`.
        return Some(if title.is(&field_query) {
            TitleRank::WholeTitle
        } else {
            TitleRank::Title
        });
    }
    if !field_query.contains(' ') {
        return Some(TitleRank::Elsewhere);
    }
    let hints: Vec<String> = pull_requests
        .iter()
        .map(|(link, link_title)| {
            let number = link["number"].as_u64().unwrap_or_default();
            match link_title {
                Some(link_title) => format!("#{number} {link_title}"),
                None => format!("#{number}"),
            }
        })
        .chain([branch.to_owned(), project_title.to_owned()])
        .collect();
    let explained = |words: &str| {
        hints
            .iter()
            .any(|hint| conn_engine::field_holds_words(hint, words))
    };
    if explained(&field_query) {
        return Some(TitleRank::Elsewhere);
    }
    let rest = field_query
        .split(' ')
        .filter(|word| !conn_engine::field_holds_words(project_title, word))
        .collect::<Vec<_>>()
        .join(" ");
    (!rest.is_empty() && rest != field_query && explained(&rest)).then_some(TitleRank::Elsewhere)
}

/// How a title hit ranks, worst first: a match outside the title (a PR, the branch, the
/// project or a reference) weighs less than one the title shows (`rankSearchGroups`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TitleRank {
    Elsewhere,
    Title,
    WholeTitle,
}

/// `threadFieldQuery`: a `pr`, `pull` or `pull request` before a number goes, then a `#`, and the
/// app's worktree branch prefix, so the query reads as the stored fields do.
fn thread_field_query(query: &str) -> String {
    let unprefixed = ["pr", "pull request", "pull"]
        .iter()
        .find_map(|prefix| {
            let rest = query.strip_prefix(prefix)?.trim_start();
            rest.trim_start_matches('#')
                .starts_with(|c: char| c.is_ascii_digit())
                .then_some(rest)
        })
        .unwrap_or(query);
    let unprefixed = unprefixed
        .strip_prefix('#')
        .map_or(unprefixed, str::trim_start);
    // `FLAT_BRANCH_QUERY_PREFIX_PATTERN`: "t3-" before up to eight hex digits, while they are typed.
    searchable_branch(unprefixed)
        .split(' ')
        .map(|word| match word.strip_prefix("t3-") {
            Some(hex) if (1..=8).contains(&hex.len()) && hex.bytes().all(is_lower_hex) => hex,
            _ => word,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `searchableBranch`: a branch without the app's worktree prefix ("t3/", "t3code/", or "t3-"
/// before eight hex digits), which nearly every thread's branch has.
fn searchable_branch(branch: &str) -> &str {
    let nested = ["t3/", "t3code/"].iter().find_map(|prefix| {
        branch
            .strip_prefix(prefix)
            .filter(|rest| rest.starts_with(|c: char| !c.is_whitespace()))
    });
    let flat = || {
        branch
            .strip_prefix("t3-")
            .filter(|hex| hex.len() == 8 && hex.bytes().all(is_lower_hex))
    };
    nested.or_else(flat).unwrap_or(branch)
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

/// `matchReference`: ids and links have many word starts, so only a query of eight or more
/// characters matches them, anywhere when it holds a digit (never cutting a number short),
/// else at the start.
fn reference_hit(query: &str, thread: &Value, pull_requests: &[(&Value, Option<&str>)]) -> bool {
    const REFERENCE_PREFIX_MIN: usize = 8;
    if query.encode_utf16().count() < REFERENCE_PREFIX_MIN {
        return false;
    }
    let anywhere = query.chars().any(char::is_numeric);
    let not_cut = |text: &str, end: usize| {
        !text
            .get(end..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(char::is_numeric)
    };
    let matches = |reference: &str| {
        let folded = reference.to_lowercase();
        let at = folded.find(query);
        if anywhere {
            at.is_some_and(|at| not_cut(&folded, at + query.len()))
                || (query.starts_with(&folded) && not_cut(query, folded.len()))
        } else {
            at == Some(0)
        }
    };
    let references = pull_requests.iter().flat_map(|(link, _)| {
        let repository = link["repository"].as_str().unwrap_or_default();
        let number = link["number"].as_u64().unwrap_or_default();
        [
            format!("{repository}#{number}"),
            link["url"].as_str().unwrap_or_default().to_owned(),
        ]
    });
    thread["id"].as_str().is_some_and(matches) || references.into_iter().any(|r| matches(&r))
}

/// The tool's `limit` default, and the message hits `searchThreads` asks the index for.
const SEARCH_DEFAULT_LIMIT: usize = 50;
const SEARCH_MESSAGE_LIMIT: usize = 50;
/// `THREAD_SEARCH_QUERY_MAX_LENGTH`.
const SEARCH_QUERY_MAX_LENGTH: usize = 200;

fn search_match(
    cx: &Cx<'_>,
    thread: &Value,
    source: &str,
    snippet: Option<String>,
    at: Option<Value>,
) -> Value {
    let id = thread["id"].as_str().unwrap_or_default();
    let title = thread["title"].as_str().unwrap_or_default();
    let mut out = json!({
        "threadId": id, "projectId": thread["projectId"], "title": title,
        "link": cx.link(id, title), "source": source,
    });
    if let Some(snippet) = snippet {
        out["snippet"] = json!(snippet);
        out["messageCreatedAt"] = at.unwrap_or(Value::Null);
    }
    out
}

/// A mode the caller asked for, never broader than its own (TS `resolveRuntimeMode`).
fn resolve_mode(
    limit: &str,
    requested: Option<&str>,
    rank: fn(&str) -> usize,
    code: &'static str,
    noun: &str,
) -> Result<String, ToolError> {
    let resolved = match requested {
        None | Some("inherit") => limit,
        Some(mode) => mode,
    };
    if rank(resolved) > rank(limit) {
        return Err(fail(
            code,
            format!("Child {noun} mode {resolved} is broader than parent mode {limit}."),
        ));
    }
    Ok(resolved.to_owned())
}

pub(crate) fn resolve_runtime_mode(
    limit: &str,
    requested: Option<&str>,
) -> Result<String, ToolError> {
    resolve_mode(
        limit,
        requested,
        runtime_rank,
        "runtime_mode_escalation_denied",
        "runtime",
    )
}

pub(crate) fn resolve_interaction_mode(
    limit: &str,
    requested: Option<&str>,
) -> Result<String, ToolError> {
    resolve_mode(
        limit,
        requested,
        interaction_rank,
        "interaction_mode_escalation_denied",
        "interaction",
    )
}

/// Starts a thread through the engine's `launchThread`; returns its projection.
pub(super) async fn launch_thread(cx: &Cx<'_>, input: Value) -> ToolResult {
    match cx.engine().launch_thread(input).await {
        Ok(result) => Ok(result["projection"].clone()),
        Err(EngineError::Rejected(error)) => Err(fail(
            "invalid_request",
            error["message"]
                .as_str()
                .unwrap_or("The thread could not start.")
                .to_owned(),
        )),
        Err(EngineError::Internal(message)) => Err(internal(message)),
    }
}

/// `delegate_task_launch`: another environment's `delegate_task` starts its child here, so the
/// thread keeps `delegatedFrom` and shows under that parent's subagents, never in the main list.
/// Only a client that may start threads may use it: a peer link, an Orbit held session, or the
/// session Orbit pairs for another Node (a one-time-token session, which no field tells apart
/// from a device's). Such a session may already start and organize any thread here; the
/// marker changes only where clients list this one. `conn_thread_launch` still drops
/// `delegatedFrom` for those callers that do not name a remote thread.
pub(super) async fn delegate_launch(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let Caller::Client(client) = cx.caller else {
        return Err(fail(
            "capability_denied",
            "Only another environment's delegate_task launches a thread this way.",
        ));
    };
    // A read-only client gets the access refusal, never a doubt about this server's version.
    cx.writing_caller().await?;
    let from = args
        .get("delegatedFrom")
        .and_then(|from| from_json::<OrchestrationV2LinkedSender>(from.clone()).ok())
        .filter(|from| {
            !from.environment_id.trim().is_empty()
                && !from.thread_id.trim().is_empty()
                && from.environment_id != cx.config().environment_id
        })
        .ok_or_else(|| {
            fail(
                "invalid_request",
                "delegatedFrom must name the parent thread in another environment.",
            )
        })?;
    // A link or held session says which thread it calls for; the parent must be that one.
    if let Some(sender) = &client.sender_thread
        && (sender.environment_id != from.environment_id || sender.thread_id != from.thread_id)
    {
        return Err(fail(
            "invalid_request",
            "delegatedFrom must name the calling thread.",
        ));
    }
    launch(cx, args).await
}

pub(super) async fn launch(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let limits = cx.writing_caller().await?;
    let own = cx.caller_projection().await?;
    if bool_arg(args, "scratch") == Some(true) {
        return Err(fail(
            "invalid_request",
            "Conn Server has no Scratch folder yet. Pass projectId.",
        ));
    }
    if args
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(fail(
            "invalid_request",
            "A new thread accepts only pending attachment uploads, and Conn Server takes none yet.",
        ));
    }
    let project_id = match str_arg(args, "projectId") {
        Some(id) => id.to_owned(),
        None => own
            .as_ref()
            .and_then(|p| p["thread"]["projectId"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                fail(
                    "target_required",
                    "Pass projectId: this MCP client is not running inside a Conn thread.",
                )
            })?,
    };
    // A retry with the same key replays the first launch: the ids derive from the caller
    // and the key, and the engine replays a command it already accepted.
    let command_id = match str_arg(args, "clientRequestId") {
        Some(key) => cx.hashed_id("mcp:launch:", key),
        None => format!("mcp:launch:{}", conn_support::uuid_v4()),
    };
    if str_arg(args, "clientRequestId").is_some() {
        match cx.projection(&command_id).await {
            Ok(launched)
                if launched["thread"]["deletedAt"].is_null()
                    && launched["thread"]["projectId"] != project_id.as_str() =>
            {
                return Err(fail(
                    "invalid_request",
                    "A launch retry must use the original project.",
                ));
            }
            Ok(_)
            | Err(ToolError::Failure {
                code: "thread_not_found",
                ..
            }) => {}
            Err(other) => return Err(other),
        }
    }
    // A retry is checked too: the path is what the thread binds.
    if let Some(strategy) = args.get("workspaceStrategy")
        && strategy["type"] == "existing_worktree"
    {
        let root = super::worktree::project(cx, &json!({"projectId": project_id}))
            .await
            .map_err(|_| fail("invalid_request", "The project was not found."))?["workspaceRoot"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert_project_worktree(&root, strategy["worktreePath"].as_str().unwrap_or_default())
            .await?;
    }
    let model_selection = args
        .get("modelSelection")
        .cloned()
        .or_else(|| own.as_ref().map(|p| p["thread"]["modelSelection"].clone()))
        .or_else(|| projects::default_model_selection(cx))
        .ok_or_else(|| {
            fail(
                "invalid_request",
                "Pass modelSelection: the project has no default model. orchestrator_capabilities lists providers and models.",
            )
        })?;
    // An instance the settings do not enable is refused by the engine's dispatch with T3's
    // text (`ThreadManagementProviderInstanceDisabledError`); T3 checks nothing else here.
    let mut model_selection = normalize_selection(model_selection);
    // A task's selection (`exact`, or a neutral `effort`) is checked against the listing, and its
    // `effort` becomes the driver's option. A retry of a launch the engine already handled replays
    // its receipt, so it only drops both keys: a later change of the listing must not refuse a
    // launch that was accepted.
    if args.get("modelSelection").is_some() {
        let exact = take_exact(&mut model_selection)?;
        if exact || model_selection.get("effort").is_some() {
            if starts_new_work(cx, &command_id, str_arg(args, "message").is_some()).await? {
                resolve_task_selection(cx, &mut model_selection)?;
            } else if let Some(map) = model_selection.as_object_mut() {
                map.remove("effort");
            }
        }
    }
    // A caller's own Codex or Claude effort must be one the model lists now, and a Claude model
    // one the instance's CLI can run, before new work starts. A delegate launch keeps its own
    // admission.
    if args.get("modelSelection").is_some()
        && !args.get("delegatedFrom").is_some_and(Value::is_object)
        && starts_new_work(cx, &command_id, str_arg(args, "message").is_some()).await?
    {
        // Both refusals carry `task_refusal`, so a task can show why its launch failed.
        check_codex_effort(cx, &model_selection)
            .map_err(|e| e.task_refusal(TaskRefusal::Effort))?;
        check_claude_launch_effort(cx, &model_selection)?;
    }
    let runtime_mode = resolve_runtime_mode(&limits.runtime_mode, str_arg(args, "runtimeMode"))?;
    let interaction_mode =
        resolve_interaction_mode(&limits.interaction_mode, str_arg(args, "interactionMode"))?;
    // `root`, `existing_worktree` and `worktree` go to the engine's launch, which makes a new
    // worktree through the server's host before the thread exists.
    let strategy = match local_bound_parent(cx, args).await? {
        // A subagent of a thread bound to its own folder works in that folder (Phase 2G-3):
        // the engine checks the folder and its switch as for any folder launch.
        // The engine canonicalizes a launch folder again, so a saved path that now resolves
        // elsewhere would bind the child to a different folder than its parent. The saved
        // folder must still be exactly itself before a launch inherits it.
        Some(folder) => match args.get("workspaceStrategy") {
            None => {
                verify_saved_folder(&folder).await?;
                json!({"type": "existing_folder", "folderPath": folder})
            }
            Some(strategy)
                if strategy["type"] == "existing_folder"
                    && strategy["folderPath"] == folder.as_str() =>
            {
                verify_saved_folder(&folder).await?;
                strategy.clone()
            }
            Some(_) => {
                return Err(fail(
                    "invalid_request",
                    format!(
                        "A subagent of a thread bound to the folder {folder} works in that \
                         folder. Omit workspaceStrategy."
                    ),
                ));
            }
        },
        None => args
            .get("workspaceStrategy")
            .cloned()
            .unwrap_or_else(|| json!({"type": "root"})),
    };
    let mut input = json!({
        "commandId": command_id,
        "threadId": command_id,
        "projectId": project_id,
        "title": str_arg(args, "title").unwrap_or_default(),
        "modelSelection": model_selection,
        "runtimeMode": runtime_mode,
        "interactionMode": interaction_mode,
        "workspaceStrategy": strategy,
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    if let Some(message) = str_arg(args, "message") {
        input["initialMessage"] = json!({
            "messageId": command_id,
            "text": message,
            "attachments": [],
        });
    }
    if let Some(origin) = cx.link_origin().await? {
        input["linkOrigin"] = origin;
    }
    // `call` kept it only for a link's own client, an agent naming its own thread here, or
    // another environment's `delegate_task` ([`delegate_launch`]).
    if let Some(from) = args
        .get("delegatedFrom")
        .filter(|from| from.is_object())
        .and_then(|from| from_json::<OrchestrationV2LinkedSender>(from.clone()).ok())
    {
        input["delegatedFrom"] = json!(from);
    }
    let projection = launch_thread(cx, input).await?;
    let thread = &projection["thread"];
    let id = thread["id"].as_str().unwrap_or_default();
    let run = projection["runs"].as_array().and_then(|runs| {
        runs.iter()
            .find(|r| r["userMessageId"] == command_id.as_str())
    });
    Ok(json!({
        "threadId": id,
        "link": cx.link(id, thread["title"].as_str().unwrap_or_default()),
        "projectId": thread["projectId"],
        "modelSelection": thread["modelSelection"],
        "runId": run.map_or(Value::Null, |r| r["id"].clone()),
        "status": run.map_or(Value::Null, |r| r["status"].clone()),
    }))
}

/// Refuses a parent's saved folder that no longer resolves to exactly itself, is missing, is
/// not a directory, cannot be entered, or is empty. Nothing is made before this check.
async fn verify_saved_folder(folder: &str) -> Result<(), ToolError> {
    conn_engine::directory::verify_folder_async(folder.to_owned())
        .await
        .map_err(|message| fail("invalid_request", message))
}

/// The folder of the local thread a launch names as its parent (`delegatedFrom` in this
/// environment), when that thread is bound to its own folder. A binding that is not a usable
/// path still binds: its folder is then empty, and the engine refuses the launch.
async fn local_bound_parent(cx: &Cx<'_>, args: &Args) -> Result<Option<String>, ToolError> {
    let Some(from) = args
        .get("delegatedFrom")
        .filter(|from| from.is_object())
        .and_then(|from| from_json::<OrchestrationV2LinkedSender>(from.clone()).ok())
    else {
        return Ok(None);
    };
    if from.environment_id != cx.config().environment_id {
        return Ok(None);
    }
    let parent = match cx.projection(&from.thread_id).await {
        Ok(parent) => parent,
        Err(ToolError::Failure {
            code: "thread_not_found",
            ..
        }) => return Ok(None),
        Err(other) => return Err(other),
    };
    Ok(
        conn_engine::directory::is_bound(&parent["thread"]).then(|| {
            parent["thread"][conn_engine::directory::FOLDER_FIELD]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        }),
    )
}

/// Whether a launch under `command_id` would make a thread or a run. A launch the engine
/// handled, accepted or refused, replays from its receipt; only its idle thread still takes a
/// first message as a new run.
async fn starts_new_work(cx: &Cx<'_>, command_id: &str, message: bool) -> Result<bool, ToolError> {
    let engine = cx.engine();
    // An older build sent the first message as its own command; the engine replays it.
    if engine
        .has_receipt(&format!("{command_id}:initial-message"))
        .await
        .map_err(internal)?
    {
        return Ok(false);
    }
    if !engine.has_receipt(command_id).await.map_err(internal)? {
        return Ok(true);
    }
    if !message
        || engine
            .created_run_status(command_id)
            .await
            .map_err(internal)?
            .is_some()
    {
        return Ok(false);
    }
    // No run came with the launch: a live thread it made takes this message as its first run.
    match cx.projection(command_id).await {
        Ok(launched) => Ok(launched["thread"]["deletedAt"].is_null()),
        Err(ToolError::Failure {
            code: "thread_not_found",
            ..
        }) => Ok(false),
        Err(other) => Err(other),
    }
}

/// Codex's effort option, as its model descriptors name it (`mapCodexModelCapabilities`).
const CODEX_EFFORT: &str = "reasoningEffort";

/// The effort values a selection asks for, as the engine stores them: an option array as given;
/// an option map with its keys and values trimmed. A blank or non-text value leaves the
/// provider's default.
fn requested_efforts(options: &Value) -> Vec<&str> {
    match options {
        Value::Array(list) => list
            .iter()
            .filter(|o| o["id"] == CODEX_EFFORT)
            .filter_map(|o| o["value"].as_str())
            .filter(|v| !v.trim().is_empty())
            .collect(),
        Value::Object(map) => map
            .iter()
            .filter(|(id, _)| id.trim() == CODEX_EFFORT)
            .filter_map(|(_, v)| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Refuses an effort that the selected Codex model does not list in the Station's current
/// provider listing, the one `orchestrator_capabilities` reads. A model that is not listed, or
/// whose descriptor has no effort choices, is left to the engine and the provider as before.
pub(super) fn check_codex_effort(cx: &Cx<'_>, selection: &Value) -> Result<(), ToolError> {
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Ok(());
    };
    let requested = requested_efforts(&selection["options"]);
    if requested.is_empty() {
        return Ok(());
    }
    let providers = (cx.config().providers)();
    let Some(provider) = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .filter(|p| p["driver"] == "codex")
    else {
        return Ok(());
    };
    let choices = provider["models"]
        .as_array()
        .and_then(|models| models.iter().find(|m| m["slug"] == model))
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array())
        .and_then(|d| {
            d.iter()
                .find(|d| d["id"] == CODEX_EFFORT && d["type"] == "select")
        })
        .and_then(|d| d["options"].as_array())
        .filter(|choices| !choices.is_empty());
    let Some(choices) = choices else {
        return Ok(());
    };
    let allowed: Vec<&str> = choices.iter().filter_map(|c| c["id"].as_str()).collect();
    match requested.into_iter().find(|v| !allowed.contains(v)) {
        Some(rejected) => Err(fail(
            "invalid_request",
            format!(
                "Model {model} on Codex instance {instance} does not support {CODEX_EFFORT} \"{rejected}\". Choose one of: {}. orchestrator_capabilities lists each model's current options.",
                allowed.join(", ")
            ),
        )),
        None => Ok(()),
    }
}

/// Claude's effort option, as its model descriptors name it.
const CLAUDE_EFFORT: &str = "effort";

/// The effort a Claude turn reads from a selection: the first `effort` entry the engine
/// stores (an option map becomes entries with trimmed keys and values, blank text and
/// non-text values other than booleans dropped), trimmed as the provider trims it. `None`
/// when that entry is not text or is blank: the provider's default then applies.
fn requested_claude_effort(options: &Value) -> Option<&str> {
    let value = match options {
        Value::Array(list) => list
            .iter()
            .find(|o| o["id"] == CLAUDE_EFFORT)?
            .get("value")?,
        Value::Object(map) => map.iter().find_map(|(id, v)| {
            let kept = v.is_boolean() || v.as_str().is_some_and(|s| !s.trim().is_empty());
            (id.trim() == CLAUDE_EFFORT && kept).then_some(v)
        })?,
        _ => return None,
    };
    Some(value.as_str()?.trim()).filter(|v| !v.is_empty())
}

/// Refuses a launch's Claude model or effort that the Station's current provider listing, the
/// one `orchestrator_capabilities` reads, rules out. Only an enabled `claudeAgent` instance is
/// checked, from one read of its full entry. A model the instance says needs a newer Claude
/// Code ([`update_required_refusal`]) is refused whatever the effort. Then a model listed
/// under its exact slug with a populated effort select has its effort checked. The legacy
/// `ultracode` effort passes where the model has the Ultracode toggle, which the provider
/// turns it into.
fn check_claude_launch_effort(cx: &Cx<'_>, selection: &Value) -> Result<(), ToolError> {
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Ok(());
    };
    let providers = (cx.config().providers)();
    let Some(provider) = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .filter(|p| p["driver"] == "claudeAgent")
    else {
        return Ok(());
    };
    if let Some(refusal) = update_required_refusal(instance, provider, model) {
        return Err(fail("invalid_request", refusal).task_refusal(TaskRefusal::Model));
    }
    let Some(requested) = requested_claude_effort(&selection["options"]) else {
        return Ok(());
    };
    match claude_effort_refusal(instance, provider, model, requested) {
        Some(refusal) => Err(fail("invalid_request", refusal).task_refusal(TaskRefusal::Effort)),
        None => Ok(()),
    }
}

/// Refuses an idle thread's new Claude effort that the Station's current listing rules out,
/// for `conn_thread_configure`. Only an explicit ranked effort ([`CLAUDE_RANKED_EFFORTS`]) on
/// an enabled `claudeAgent` instance is checked, as a launch checks it; every other effort,
/// and a model the instance lists only as needing an update, is left as before.
pub(super) fn check_claude_ranked_effort(cx: &Cx<'_>, selection: &Value) -> Result<(), ToolError> {
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Ok(());
    };
    let Some(requested) = requested_claude_effort(&selection["options"])
        .filter(|effort| CLAUDE_RANKED_EFFORTS.contains(effort))
    else {
        return Ok(());
    };
    let providers = (cx.config().providers)();
    let Some(provider) = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .filter(|p| p["driver"] == "claudeAgent")
    else {
        return Ok(());
    };
    match claude_effort_refusal(instance, provider, model, requested) {
        Some(refusal) => Err(fail("invalid_request", refusal)),
        None => Ok(()),
    }
}

/// The key of a `modelSelection` that marks a task's selection: `exact: true` asks the Station
/// to check the instance and the model against its listing, whether or not an `effort` comes
/// with it. The Station removes the key; a caller without it is an ordinary caller. A Station
/// that does not know the key keeps it in the saved selection, so the caller can see that the
/// check did not run.
pub(super) const EXACT_KEY: &str = "exact";

/// Removes the [`EXACT_KEY`] marker from a selection and says whether it asked for the check.
/// Only a boolean is a marker; `false` is the ordinary caller.
pub(super) fn take_exact(selection: &mut Value) -> Result<bool, ToolError> {
    match selection
        .as_object_mut()
        .and_then(|map| map.remove(EXACT_KEY))
    {
        None => Ok(false),
        Some(Value::Bool(exact)) => Ok(exact),
        Some(_) => Err(fail(
            "invalid_request",
            format!("A selection's {EXACT_KEY} must be true or false."),
        )),
    }
}

/// The select descriptor of `model` (an entry of the instance's listing) that carries its
/// reasoning effort, or `None` when the model advertises none or the entry is ambiguous.
///
/// A descriptor with the `reasoning` role is the one, whatever its ID (Antigravity's
/// `thought_level`, named by the agent's own option). Without that role, the driver's own
/// descriptor ID decides: `claudeAgent` `effort`; `codex` and `grok` `reasoningEffort`. A driver
/// that is not named here and sets no role has no effort. The instance's ID plays no part.
fn effort_descriptor<'a>(driver: &str, model: &'a Value) -> Option<&'a Value> {
    let selects = || {
        model["capabilities"]["optionDescriptors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["type"] == "select")
    };
    let mut reasoning = selects().filter(|d| d["role"] == "reasoning");
    if let Some(first) = reasoning.next() {
        return reasoning.next().is_none().then_some(first);
    }
    let id = match driver {
        "claudeAgent" => CLAUDE_EFFORT,
        "codex" | "grok" => CODEX_EFFORT,
        _ => return None,
    };
    selects().find(|d| d["id"] == id)
}

/// Checks a task's selection against the Station's listing, then turns its neutral `effort` into
/// the model's effort option and removes `effort`. The caller removed [`EXACT_KEY`] already.
///
/// The instance's driver and the descriptor the model advertises pick the option
/// ([`effort_descriptor`]), so a custom instance ID works; tiered model IDs go as given. An
/// effort must be one of that descriptor's choices. Nothing is normalized, defaulted or
/// substituted: an instance the settings do not enable or a model not listed under its exact
/// slug is refused with the typed `task_refusal` `model_refused`, whether or not an effort is
/// asked for. A model with no effort descriptor, or an effort it does not list, is refused with
/// `effort_refused`. An `options` entry for the same option beside `effort` is an invalid
/// request.
pub(super) fn resolve_task_selection(cx: &Cx<'_>, selection: &mut Value) -> Result<(), ToolError> {
    let refused = |kind, message: String| fail("invalid_request", message).task_refusal(kind);
    let Some(map) = selection.as_object_mut() else {
        return Err(fail(
            "invalid_request",
            "A selection must be an object with an instanceId and a model.",
        ));
    };
    let effort = map.remove("effort");
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Err(fail(
            "invalid_request",
            "A task's selection needs an instanceId and a model.",
        ));
    };
    let providers = (cx.config().providers)();
    let provider = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .ok_or_else(|| {
            refused(
                TaskRefusal::Model,
                format!("Provider instance {instance} is not available. orchestrator_capabilities lists the instances."),
            )
        })?;
    let listed = provider["models"]
        .as_array()
        .and_then(|models| models.iter().find(|m| m["slug"] == model))
        .ok_or_else(|| {
            refused(
                TaskRefusal::Model,
                format!("Model {model} is not listed on instance {instance}. orchestrator_capabilities lists the models."),
            )
        })?;
    let Some(effort) = effort else {
        // No effort: the model's own default stays, and no option is sent.
        return Ok(());
    };
    let requested = effort
        .as_str()
        .filter(|effort| !effort.trim().is_empty() && effort.trim() == *effort)
        .ok_or_else(|| {
            refused(
                TaskRefusal::Effort,
                "The selection's effort must be nonblank text without outer spaces.".to_owned(),
            )
        })?;
    let driver = provider["driver"].as_str().unwrap_or_default();
    let descriptor = effort_descriptor(driver, listed);
    let option = descriptor
        .and_then(|d| d["id"].as_str())
        .unwrap_or_default();
    let allowed: Vec<&str> = descriptor
        .and_then(|d| d["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if option.is_empty() || allowed.is_empty() {
        return Err(refused(
            TaskRefusal::Effort,
            format!(
                "Model {model} on {driver} instance {instance} lists no effort choices, so it takes no effort. orchestrator_capabilities lists each model's current options."
            ),
        ));
    }
    if !allowed.contains(&requested) {
        return Err(refused(
            TaskRefusal::Effort,
            format!(
                "Model {model} on {driver} instance {instance} does not support {option} \"{requested}\". Choose one of: {}. orchestrator_capabilities lists each model's current options.",
                allowed.join(", ")
            ),
        ));
    }
    let named = |id: &str| id.trim() == option;
    let given = match &selection["options"] {
        Value::Array(list) => list.iter().any(|o| o["id"].as_str().is_some_and(named)),
        Value::Object(map) => map.keys().any(|id| named(id)),
        _ => false,
    };
    if given {
        return Err(fail(
            "invalid_request",
            format!("Pass the effort once: either effort or options.{option}, not both."),
        ));
    }
    match &mut selection["options"] {
        Value::Array(list) => list.push(json!({"id": option, "value": requested})),
        Value::Object(map) => {
            map.insert(option.to_owned(), json!(requested));
        }
        options @ Value::Null => *options = json!({ option: requested }),
        _ => {
            return Err(fail(
                "invalid_request",
                "A selection's options must be an object or an array.",
            ));
        }
    }
    Ok(())
}

/// The refusal for `requested` on a Claude instance's listing entry: only a model listed under
/// its exact slug with an effort select of usable choice IDs is checked. The legacy
/// `ultracode` effort passes where the model has the Ultracode toggle, which the provider
/// turns it into; the toggle admits nothing else.
fn claude_effort_refusal(
    instance: &str,
    provider: &Value,
    model: &str,
    requested: &str,
) -> Option<String> {
    let descriptors = provider["models"]
        .as_array()
        .and_then(|models| models.iter().find(|m| m["slug"] == model))
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array())?;
    let allowed: Vec<&str> = descriptors
        .iter()
        .find(|d| d["id"] == CLAUDE_EFFORT && d["type"] == "select")
        .and_then(|d| d["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    let toggle = descriptors
        .iter()
        .any(|d| d["id"] == "ultracode" && d["type"] == "boolean");
    if allowed.is_empty() || allowed.contains(&requested) || (requested == "ultracode" && toggle) {
        return None;
    }
    Some(format!(
        "Model {model} on Claude instance {instance} does not support {CLAUDE_EFFORT} \"{requested}\". Choose one of: {}. orchestrator_capabilities lists each model's current options.",
        allowed.join(", ")
    ))
}

/// The refusal for launching `model` on a Claude instance whose entry gives explicit evidence
/// that its Claude Code is too old for it: no exact `models` entry for the nonblank slug, and
/// one or more exact `updateRequiredModels` entries that all name the same nonblank
/// `minVersion`. Anything less (an alias, an unlisted model, missing, blank, non-text or
/// conflicting minimums, an entry without the list) is left alone, as the Claude provider's
/// own model switch leaves it. Versions are not compared: the status probe did that.
fn update_required_refusal(instance: &str, entry: &Value, model: &str) -> Option<String> {
    if model.trim().is_empty() {
        return None;
    }
    let listed = |key: &str| {
        entry[key]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter(move |m| m["slug"].as_str() == Some(model))
    };
    if listed("models").next().is_some() {
        return None;
    }
    let mut minimum = None;
    for required in listed("updateRequiredModels") {
        let min = required["minVersion"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())?;
        if minimum.is_some_and(|known| known != min) {
            return None;
        }
        minimum = Some(min);
    }
    let minimum = minimum?;
    let installed = entry["version"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" The instance reports Claude Code {v}."))
        .unwrap_or_default();
    Some(format!(
        "Model {model} on Claude instance {instance} requires Claude Code {minimum} or newer.{installed} Update Claude Code for this instance and refresh its provider status, or choose a model the instance lists as available (orchestrator_capabilities lists them). Then retry this launch with the same clientRequestId."
    ))
}

/// TS `assertProjectWorktree`: an `existing_worktree` launch binds only one of the project's
/// git worktrees (its root among them), never any folder on the host. The engine's launch
/// applies the same rule for every client; this check answers first with the MCP hint.
async fn assert_project_worktree(root: &str, worktree_path: &str) -> Result<(), ToolError> {
    if !conn_vcs::worktree::is_project_worktree(
        std::path::Path::new(root),
        std::path::Path::new(worktree_path),
    )
    .await
    {
        return Err(fail(
            "invalid_request",
            "worktreePath must be one of the project's git worktrees. conn_worktree_list shows them.",
        ));
    }
    Ok(())
}

/// `{instanceId, model, options?}`; `provider` names the instance in older clients.
pub(super) fn normalize_selection(mut selection: Value) -> Value {
    if selection["instanceId"].is_null()
        && let Some(provider) = selection.get("provider").cloned()
    {
        selection["instanceId"] = provider;
    }
    if let Some(map) = selection.as_object_mut() {
        map.remove("provider");
        map.retain(|_, v| !v.is_null());
    }
    selection
}

pub(super) async fn send(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let (id, projection) = chip_thread(cx, args).await?;
    let id = id.as_str();
    cx.writes_threads(&[str_arg(args, "threadId").map(|_| id)])
        .await?;
    // `ThreadManagementThreadArchivedError` maps to `thread_not_sendable`.
    if let Some(refusal) = conn_engine::send_refusal(&projection["thread"]) {
        return Err(fail("thread_not_sendable", refusal));
    }
    let fresh = bool_arg(args, "freshContext") == Some(true);
    // A fresh send never joins a running turn, so it needs none to steer or restart.
    let mode = match str_arg(args, "mode").unwrap_or("auto") {
        "steer" | "restart" if fresh => "queue",
        mode => mode,
    };
    let key = Cx::request_key(args);
    let message_id = cx.stable_id("message", "thread-send", &key);
    let command_id = cx.stable_id("command", "thread-send", &key);
    // `ThreadManagementService.sendToThread`: steer and restart need a running provider turn;
    // auto steers one if there is one, else starts or queues as the engine sees fit; queue
    // waits behind the active run. A run still preparing or starting its turn is not
    // steerable, so auto never becomes a deferred steer whose run the turn would cancel.
    let steerable = if mode == "queue" {
        None
    } else {
        view::steerable_run(&projection).and_then(|r| r["id"].as_str().map(str::to_owned))
    };
    let explicit_steer = matches!(mode, "steer" | "restart");
    // A retry with the same `clientRequestId` replays the first send, whose turn may have
    // ended since (T3's `hasReceipt`): the engine replays it without a target turn.
    let replay = || {
        projection["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|m| m["id"] == message_id.as_str()))
    };
    if explicit_steer && steerable.is_none() && !replay() {
        let verb = if mode == "steer" {
            "steered"
        } else {
            "restarted"
        };
        return Err(fail(
            "thread_not_sendable",
            format!("Thread {id} has no running turn that can be {verb}."),
        ));
    }
    let dispatch_mode = match (mode, steerable) {
        ("restart", Some(run)) if !fresh => {
            json!({"type": "restart_active", "targetRunId": run})
        }
        ("steer" | "auto", Some(run)) if !fresh => {
            json!({"type": "steer_active", "targetRunId": run})
        }
        ("queue", _) | (_, Some(_)) => json!({"type": "queue_after_active"}),
        _ => json!({"type": "start_immediately"}),
    };
    if mode == "queue"
        && !fresh
        && let Some(selection) = first_send_selection(&projection, args)
    {
        // The Codex check comes first: Claude's reads only a Claude `effort`.
        match check_codex_effort(cx, selection) {
            Err(refusal) if !sent_before(cx, &command_id).await? => {
                return Err(match refusal {
                    ToolError::Failure { code, message } => {
                        fail(code, format!("{message} {RETRY_FIRST_SEND}"))
                    }
                    other => other,
                }
                .task_refusal(TaskRefusal::Effort));
            }
            Err(_) => {}
            Ok(()) => check_first_claude_effort(cx, selection, &command_id).await?,
        }
    }
    let sender = cx.caller_thread_id().map(str::to_owned);
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": command_id,
        "threadId": id,
        "messageId": message_id,
        "text": str_arg(args, "message").unwrap_or_default(),
        "attachments": [],
        "dispatchMode": dispatch_mode,
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    if let Some(sender) = sender {
        command["senderThreadId"] = json!(sender);
    } else if let Caller::Client(ClientCaller {
        sender_thread: Some(sender),
        ..
    }) = cx.caller
    {
        // A linked environment's agent has no thread here; the link names it.
        command["linkedSender"] = json!({
            "environmentId": sender.environment_id,
            "threadId": sender.thread_id,
            "title": sender.title,
        });
    }
    if fresh {
        command["freshContext"] = json!(true);
    }
    if mode == "auto" {
        command["deliveryIntent"] = json!("auto");
    }
    cx.dispatch(command).await?;
    let projection = cx.projection(id).await?;
    let message = projection["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["id"] == message_id.as_str()))
        .ok_or_else(|| internal("message.dispatch made no message"))?;
    let run = projection["runs"]
        .as_array()
        .and_then(|runs| runs.iter().find(|r| r["id"] == message["runId"]))
        .ok_or_else(|| internal("message.dispatch made no run"))?;
    let intent = projection["turnItems"]
        .as_array()
        .and_then(|items| {
            items.iter().find(|item| {
                item["type"] == "user_message" && item["messageId"] == message_id.as_str()
            })
        })
        .and_then(|item| item["inputIntent"].as_str().map(str::to_owned));
    let delivery = match intent.as_deref() {
        None | Some("queued_turn") => "queued",
        Some("turn_start") => "started",
        _ if mode == "restart" => "restarted",
        _ => "steered",
    };
    let mut result = json!({
        "threadId": id,
        "link": cx.link(id, projection["thread"]["title"].as_str().unwrap_or_default()),
        "messageId": message_id,
        "runId": run["id"],
        "status": run["status"],
        "delivery": delivery,
    });
    // A send to a finished delegated child is a follow-up task of its own.
    if let Some(task) = run["delegatedTaskId"].as_str() {
        result["taskId"] = json!(task);
    }
    Ok(result)
}

/// Claude's ranked effort levels. Other effort IDs (custom IDs, prompt values, Ultracode) are
/// not checked here.
const CLAUDE_RANKED_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// How a refused first send goes on once the caller has corrected the thread's selection.
const RETRY_FIRST_SEND: &str = "Change the thread's effort with conn_thread_configure, then retry this send with the same clientRequestId.";

/// The saved selection of an idle thread whose first queued send is checked against the
/// Station's current listing, the one `orchestrator_capabilities` reads. An idle launch saves
/// the selection before the first prompt, and the choices can change in between. A delegated
/// child, a maintenance command and a thread with messages or runs are left alone (`None`).
fn first_send_selection<'p>(projection: &'p Value, args: &Args) -> Option<&'p Value> {
    let thread = &projection["thread"];
    let empty = |key: &str| projection[key].as_array().is_none_or(Vec::is_empty);
    let text = str_arg(args, "message").unwrap_or_default().trim();
    let skipped = thread["delegatedFrom"].is_object()
        || !empty("messages")
        || !empty("runs")
        || text.eq_ignore_ascii_case("/compact")
        || text.eq_ignore_ascii_case("/logout");
    (!skipped).then_some(&thread["modelSelection"])
}

/// Whether this send's command identity was handled before: it replays its recorded outcome,
/// so a first-send check no longer applies to it.
async fn sent_before(cx: &Cx<'_>, command_id: &str) -> Result<bool, ToolError> {
    cx.engine().has_receipt(command_id).await.map_err(internal)
}

/// How a first send refused for a model that needs a newer Claude Code goes on: the launch's
/// own retry sentence, which [`update_required_refusal`] ends with, does not apply to a send.
const RETRY_UPDATE_REQUIRED_LAUNCH: &str = " Then retry this launch with the same clientRequestId.";
const RETRY_UPDATE_REQUIRED_SEND: &str = " To choose an available model, change the thread's model with conn_thread_configure, then retry this send with the same clientRequestId.";

/// Refuses the first queued send (see [`first_send_selection`]) of a Claude thread whose saved
/// model the instance now says needs a newer Claude Code ([`update_required_refusal`], as a
/// launch checks it), whatever the effort, or whose saved ranked effort its model no longer
/// offers. Both read one current listing. A send this command identity already made replays
/// as before; another driver, an unlisted model, and an effort descriptor that is not a
/// populated select are left alone. The refusal comes before dispatch, so it records nothing
/// and the same request ID can retry.
async fn check_first_claude_effort(
    cx: &Cx<'_>,
    selection: &Value,
    command_id: &str,
) -> Result<(), ToolError> {
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Ok(());
    };
    let providers = (cx.config().providers)();
    let provider = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .filter(|p| p["driver"] == "claudeAgent");
    if let Some(refusal) = provider.and_then(|p| update_required_refusal(instance, p, model))
        && !sent_before(cx, command_id).await?
    {
        let refusal = refusal
            .strip_suffix(RETRY_UPDATE_REQUIRED_LAUNCH)
            .unwrap_or(&refusal);
        return Err(fail(
            "invalid_request",
            format!("{refusal}{RETRY_UPDATE_REQUIRED_SEND}"),
        )
        .task_refusal(TaskRefusal::Model));
    }
    let saved = match &selection["options"] {
        Value::Array(options) => options
            .iter()
            .find(|o| o["id"] == "effort")
            .and_then(|o| o["value"].as_str()),
        Value::Object(options) => options.get("effort").and_then(Value::as_str),
        _ => None,
    };
    let Some(effort) = saved
        .map(str::trim)
        .filter(|e| CLAUDE_RANKED_EFFORTS.contains(e))
    else {
        return Ok(());
    };
    let choices = provider
        .and_then(|p| p["models"].as_array())
        .and_then(|models| models.iter().find(|m| m["slug"] == model))
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array())
        .and_then(|d| d.iter().find(|d| d["id"] == "effort"))
        .filter(|d| d["type"] == "select")
        .and_then(|d| d["options"].as_array())
        .filter(|choices| !choices.is_empty());
    let Some(choices) = choices else {
        return Ok(());
    };
    let offered: Vec<&str> = choices.iter().filter_map(|c| c["id"].as_str()).collect();
    if offered.contains(&effort) {
        return Ok(());
    }
    // Only a fresh send is checked: one this identity made replays its recorded outcome.
    if sent_before(cx, command_id).await? {
        return Ok(());
    }
    Err(fail(
        "invalid_request",
        format!(
            "Model {model} on Claude instance {instance} no longer offers effort \"{effort}\". It offers: {}. {RETRY_FIRST_SEND} orchestrator_capabilities lists each model's current options.",
            offered.join(", ")
        ),
    )
    .task_refusal(TaskRefusal::Effort))
}

/// When a wait is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Until {
    /// The run reached a terminal status (`waitForThread`, `isTerminalRunStatus`).
    Ended,
    /// As `Ended`, then the thread's other work too: `untilDelegatedWorkSettled`.
    WorkSettled,
}

const TERMINAL_RUN_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];

fn is_terminal(run: &Value) -> bool {
    TERMINAL_RUN_STATUSES.contains(&run["status"].as_str().unwrap_or_default())
}

/// `subagentHoldsCompletion` (`subagentProjection.ts`): a subagent still at work, or one whose
/// result the thread still owes a follow-up.
pub(super) fn subagent_holds_completion(task: &Value) -> bool {
    let status = task["status"].as_str().unwrap_or_default();
    let delivery = task["completionDelivery"]["state"]
        .as_str()
        .unwrap_or_default();
    matches!(status, "pending" | "running" | "waiting")
        || (status != "idle" && matches!(delivery, "pending" | "claimed"))
}

/// `backgroundWorkHoldsCompletion` (`orchestrationV2PendingBackgroundWork.ts:90`): commands and
/// monitors are as often a dev server or its watchdog as a wait, so they hold only when the
/// agent marked them awaited.
pub(super) fn background_holds_completion(task: &Value) -> bool {
    task["awaited"] == true || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
}

/// `delegatedTaskProgress` and the wait's `delegatedWorkResult`: the run whose reply is the
/// thread's answer, once no run is active and no subagent or background task holds the
/// thread. `None` while work goes on.
fn work_result(projection: &Value) -> Option<Value> {
    let runs: Vec<&Value> = projection["runs"]
        .as_array()
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    // `monitorUpdateRunIds`: a turn that only answers a monitor update is no work.
    let monitor: Vec<&Value> = projection["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| {
            m["notification"]["source"]["kind"] == "monitor"
                && m["notification"]["outcome"] == "updated"
        })
        .map(|m| &m["runId"])
        .collect();
    let work: Vec<&Value> = runs
        .iter()
        .copied()
        .filter(|run| run["status"] != "rolled_back" && !monitor.contains(&&run["id"]))
        .collect();
    let result = work
        .iter()
        .copied()
        .filter(|run| is_terminal(run) && (!run["startedAt"].is_null() || run["ordinal"] == 1))
        .max_by_key(|run| run["ordinal"].as_u64().unwrap_or(0));
    if result.is_none() && runs.iter().all(|run| is_terminal(run)) {
        return view::latest_run(projection).cloned();
    }
    let active = work
        .iter()
        .any(|run| !is_terminal(run) && !(run["status"] == "queued" && run["queueHeld"] == true));
    let holding_subagent = projection["subagents"]
        .as_array()
        .is_some_and(|tasks| tasks.iter().any(subagent_holds_completion));
    let holding_background = projection["providerThreads"]
        .as_array()
        .is_some_and(|threads| {
            threads.iter().any(|thread| {
                thread["pendingBackgroundTasks"]
                    .as_array()
                    .is_some_and(|tasks| tasks.iter().any(background_holds_completion))
            })
        });
    if active || holding_subagent || holding_background {
        return None;
    }
    result.cloned()
}

/// `latestRestartContinuation`: a restart cuts a run and goes on in a new run that names it
/// (`restartContinuationOfRunId`), so a wait on the cut run follows that chain to its newest
/// run. Recovery cancels the run and dispatches its continuation in one transaction
/// (`restart.rs`), so T3's `restartContinuationPending` gap does not exist here.
fn latest_restart_continuation<'a>(projection: &'a Value, run: &'a Value) -> &'a Value {
    let runs = projection["runs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut current = run;
    // Each step moves to a newer run, so the chain is at most as long as the list.
    for _ in 0..runs.len() {
        match runs
            .iter()
            .find(|next| next["restartContinuationOfRunId"] == current["id"])
        {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

/// Waits for a run as `until` says. No `run_id`: the thread's latest run. Returns the run
/// (`None` for a thread with no run), whether the wait timed out, and with
/// [`Until::WorkSettled`] the run with the thread's answer.
pub(super) async fn wait_for_run(
    cx: &Cx<'_>,
    thread: &str,
    run_id: Option<&str>,
    timeout: Duration,
    until: Until,
) -> Result<(Option<Value>, bool, Option<Value>), ToolError> {
    let pick = |projection: &Value| -> Result<Option<Value>, ToolError> {
        match run_id {
            Some(id) => view::run_by_id(projection, id)
                .map(|run| Some(latest_restart_continuation(projection, run).clone()))
                .ok_or_else(|| {
                    fail(
                        "run_not_found",
                        format!("Run {id} is not in thread {thread}."),
                    )
                }),
            None => Ok(view::latest_run(projection).cloned()),
        }
    };
    // The run, and whether the wait is over (with the answer's run for `WorkSettled`).
    let evaluate =
        |projection: &Value| -> Result<(Option<Value>, Option<Option<Value>>), ToolError> {
            let run = pick(projection)?;
            let Some(current) = &run else {
                return Ok((run, Some(None)));
            };
            let over = match until {
                Until::Ended => is_terminal(current).then_some(None),
                Until::WorkSettled => {
                    if is_terminal(current) {
                        work_result(projection).map(Some)
                    } else {
                        None
                    }
                }
            };
            Ok((run, over))
        };
    let deadline = tokio::time::Instant::now() + timeout;
    // The stream starts with a snapshot, then carries each committed event.
    let input = from_json(json!({"threadId": thread})).map_err(internal)?;
    let mut stream = match cx.engine().subscribe_thread(input).await {
        Ok(stream) => stream,
        Err(EngineError::Rejected(_)) => {
            return Err(fail(
                "thread_not_found",
                format!("Thread {thread} is no longer available."),
            ));
        }
        Err(EngineError::Internal(message)) => return Err(internal(message)),
    };
    let (mut current, mut over) = evaluate(&cx.projection(thread).await?)?;
    loop {
        if let Some(result) = over {
            return Ok((current, false, result));
        }
        let item = match tokio::time::timeout_at(deadline, stream.recv()).await {
            Err(_) => return Ok((current, true, None)),
            Ok(None) | Ok(Some(Err(_))) => {
                let (run, over) = evaluate(&cx.projection(thread).await?)?;
                return Ok((run, over.is_none(), over.flatten()));
            }
            Ok(Some(Ok(item))) => conn_contract::to_json(&item),
        };
        let kind = item["event"]["type"].as_str().unwrap_or_default();
        let relevant = kind.starts_with("run.")
            || kind.starts_with("runtime-request.")
            || (until == Until::WorkSettled
                && (kind.starts_with("subagent.") || kind.starts_with("provider-thread.")));
        if relevant {
            (current, over) = evaluate(&cx.projection(thread).await?)?;
        }
    }
}

pub(super) async fn wait(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = thread_id(args);
    // `loadTargetThread` and `threadNotFound`: T3's text for this tool, with a hint when the
    // id names an MCP-made thread without its `mcp:` prefix.
    if let Err(error) = cx.projection(id).await {
        let ToolError::Failure { code, .. } = &error else {
            return Err(error);
        };
        if *code != "thread_not_found" {
            return Err(error);
        }
        let prefixed = format!("mcp:{id}");
        let message = if cx.projection(&prefixed).await.is_ok() {
            format!("Thread {id} was not found. Did you mean `{prefixed}`?")
        } else {
            format!("Thread {id} was not found.")
        };
        return Err(fail("thread_not_found", message));
    }
    let timeout = args
        .get("timeoutMs")
        .and_then(Value::as_f64)
        .map_or(DEFAULT_WAIT_MS, |ms| (ms.max(1.0) as u64).min(MAX_WAIT_MS));
    let until = if bool_arg(args, "untilDelegatedWorkSettled") == Some(true) {
        Until::WorkSettled
    } else {
        Until::Ended
    };
    let (run, timed_out, result_run) = wait_for_run(
        cx,
        id,
        str_arg(args, "runId"),
        Duration::from_millis(timeout),
        until,
    )
    .await?;
    let mut out = json!({
        "threadId": id,
        "runId": run.as_ref().map_or(Value::Null, |r| r["id"].clone()),
        "status": run.as_ref().map_or(json!("idle"), |r| r["status"].clone()),
        "timedOut": timed_out,
    });
    if let Some(result) = result_run {
        out["resultRun"] = json!({"runId": result["id"], "status": result["status"]});
    }
    Ok(out)
}

pub(super) async fn interrupt(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = thread_id(args);
    cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    // `interruptThread`'s own words for a thread that does not exist.
    let projection = match cx.projection(id).await {
        Err(ToolError::Failure {
            code: "thread_not_found",
            ..
        }) => {
            return Err(fail(
                "thread_not_found",
                format!("Thread {id} was not found."),
            ));
        }
        other => other?,
    };
    let key = Cx::request_key(args);
    let reason = str_arg(args, "reason")
        .map(str::to_owned)
        .unwrap_or_else(|| "Stopped by an agent.".to_owned());
    let run = match str_arg(args, "runId") {
        Some(run_id) => Some(
            view::run_by_id(&projection, run_id)
                .ok_or_else(|| {
                    fail(
                        "run_not_found",
                        format!("Run {run_id} is not in thread {id}."),
                    )
                })?
                .clone(),
        ),
        None => view::active_run(&projection).cloned(),
    };
    let Some(run) = run else {
        return Ok(json!({"threadId": id, "runId": null, "status": "no_active_run"}));
    };
    if !view::is_live(&run) {
        return Ok(json!({"threadId": id, "runId": run["id"], "status": run["status"]}));
    }
    let command = if bool_arg(args, "stop") == Some(true) {
        // A linked environment stops a task it delegated here (`remote_tasks::stop_there`):
        // that cancel must reach the task's own delegates too, or they run on and wake it.
        // Older servers ignore the field and always cascade.
        let from_linked_parent = matches!(
            cx.caller,
            Caller::Client(c) if c.names_remote_thread() && c.sender_thread.is_some()
        );
        json!({
            "type": "thread.stop",
            "commandId": cx.stable_id("command", "thread-stop", &key),
            "threadId": id,
            "reason": reason,
            "stopDelegatedTasks": from_linked_parent,
        })
    } else {
        json!({
            "type": "run.interrupt",
            "commandId": cx.stable_id("command", "thread-interrupt", &key),
            "threadId": id,
            "runId": run["id"],
            "reason": reason,
        })
    };
    cx.dispatch(command).await?;
    Ok(json!({"threadId": id, "runId": run["id"], "status": "interrupt_requested"}))
}

pub(super) async fn update(cx: &Cx<'_>, args: &Args) -> ToolResult {
    cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    let id = target_id(cx, args)?.to_owned();
    let action = str_arg(args, "action").unwrap_or_default();
    if action == "regenerate_title" {
        return Err(fail(
            "invalid_request",
            "Conn Server cannot generate titles yet. Rename with action \"rename\" and a title.",
        ));
    }
    let title = str_arg(args, "title")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| fail("invalid_request", "Pass a non-empty title to rename."))?;
    let key = Cx::request_key(args);
    let command_id = cx.stable_id("command", "thread-update", &key);
    cx.projection(&id).await?;
    let sequence = cx
        .dispatch(json!({
            "type": "thread.metadata.update",
            "commandId": command_id,
            "threadId": id,
            "title": title,
        }))
        .await?;
    let projection = cx.projection(&id).await?;
    let thread = &projection["thread"];
    Ok(json!({
        "threadId": id,
        "action": action,
        "commandId": command_id,
        "sequence": sequence,
        "title": thread["title"],
        "titleRegeneration": null,
        "linkedPullRequest": thread.get("linkedPullRequest").cloned().unwrap_or(Value::Null),
        "updatedAt": projection["updatedAt"],
    }))
}

/// Questions an agent asked (`user_input` requests); approvals are not listed or answered.
pub(super) async fn pending_request(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let action = str_arg(args, "action").unwrap_or_default();
    if action == "respond" {
        cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    }
    let id = target_id(cx, args)?.to_owned();
    let projection = cx
        .projection(&id)
        .await
        .map_err(|_| fail("thread_not_found", "The thread was not found."))?;
    let requests = projection["runtimeRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if action == "list" {
        let ids: Vec<Value> = requests
            .iter()
            .filter(|r| r["kind"] == "user_input" && r["status"] == "pending")
            .map(|r| r["id"].clone())
            .collect();
        return Ok(json!({ "requestIds": ids }));
    }
    let request_id = str_arg(args, "requestId")
        .ok_or_else(|| fail("invalid_request", "This action needs `requestId`."))?;
    let request = requests
        .iter()
        .find(|r| r["id"] == request_id && r["kind"] == "user_input");
    let item = projection["turnItems"].as_array().and_then(|items| {
        items
            .iter()
            .find(|i| i["type"] == "user_input_request" && i["requestId"] == request_id)
    });
    let (Some(request), Some(item)) = (request, item) else {
        return Err(fail(
            "invalid_request",
            "The pending user-input request was not found.",
        ));
    };
    if request["status"] != "pending" {
        return Err(fail(
            "invalid_request",
            if request["status"] == "resolved" {
                "The user-input request was already answered.".to_owned()
            } else {
                format!(
                    "The user-input request is no longer pending ({}).",
                    request["status"].as_str().unwrap_or_default()
                )
            },
        ));
    }
    if action == "read" {
        return Ok(json!({"requestId": request_id, "questions": item["questions"]}));
    }
    let answers = args
        .get("answers")
        .cloned()
        .ok_or_else(|| fail("invalid_request", "This action needs `answers`."))?;
    let sequence = cx
        .dispatch(json!({
            "type": "runtime-request.respond",
            "commandId": format!("command:mcp:{}", conn_support::uuid_v4()),
            "threadId": id,
            "requestId": request_id,
            "answers": answers,
        }))
        .await?;
    Ok(json!({ "sequence": sequence }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wait on a cut run follows its continuations through a chain; a later run that
    /// continues nothing never answers it.
    #[test]
    fn a_restart_chain_leads_to_its_newest_run() {
        let projection = json!({ "runs": [
            { "id": "r1", "status": "cancelled", "restartContinuationOfRunId": null },
            { "id": "r2", "status": "cancelled", "restartContinuationOfRunId": "r1" },
            { "id": "r3", "status": "running", "restartContinuationOfRunId": "r2" },
            { "id": "r4", "status": "completed", "restartContinuationOfRunId": null },
        ] });
        let newest = |id: &str| {
            let run = view::run_by_id(&projection, id).unwrap();
            latest_restart_continuation(&projection, run)["id"].clone()
        };
        assert_eq!(newest("r1"), "r3");
        assert_eq!(newest("r2"), "r3");
        assert_eq!(newest("r4"), "r4");
    }

    fn row(position: i64, text: &str) -> Value {
        json!({ "position": position, "visibility": "visible", "sourceThreadId": "t",
                "sourceItemId": format!("i{position}"),
                "item": { "type": "reasoning", "runId": "r", "status": "completed",
                          "title": null, "updatedAt": "2026-01-01T00:00:00.000Z", "text": text } })
    }

    fn positions(items: &[Value]) -> Vec<i64> {
        items
            .iter()
            .filter_map(|i| i["position"].as_i64())
            .collect()
    }

    /// `scoreThreadSearch`: a project's name and a PR's number or title match together, and
    /// the PR must explain the words left after the project's name.
    #[test]
    fn a_project_name_and_a_pull_request_match_together() {
        let thread = json!({"id": "t1", "title": "Spring cleanup", "branch": "t3/8a2f1c3e",
            "pullRequests": [{"number": 7483, "repository": "example/fixture",
                "url": "https://github.com/example/fixture/pull/7483", "source": "manual",
                "snapshot": {"title": "Résumé indexing"}}]});
        let hit = |query: &str| {
            thread_hit(&conn_engine::fold_search_query(query), &thread, "Lakebed").is_some()
        };
        for query in [
            "lakebed #7483",
            "lakebed resume",
            "Lakebed résumé indexing",
            "#7483 lakebed",
            "spring #7483",
            "8a2f1c3e",
            "t3/8a2f",
        ] {
            assert!(hit(query), "{query}");
        }
        // A `pr` prefix only counts at the start, as `threadFieldQuery` strips it.
        for query in [
            "lakebed #7484",
            "lakebed draft",
            "lakebed t3",
            "lake #7483 draft",
            "lakebed pr 7483",
        ] {
            assert!(!hit(query), "{query}");
        }
        // A symbol starts a word only where a letter would (`isWordStart`): "⚙" sits inside
        // "fix⚙", and only punctuation brings its own boundary.
        let gear = json!({"id": "t2", "title": "Spring cleanup",
            "pullRequests": [{"number": 12, "repository": "example/fixture",
                "url": "https://github.com/example/fixture/pull/12", "source": "manual",
                "snapshot": {"title": "fix⚙ settings"}}]});
        let hit = |query: &str| {
            thread_hit(&conn_engine::fold_search_query(query), &gear, "Lakebed").is_some()
        };
        assert!(hit("lakebed settings"));
        assert!(!hit("lakebed ⚙"));
    }

    #[test]
    fn a_read_keeps_the_end_it_pages_toward_within_the_byte_budget() {
        // 20 rows of 2,000 bytes of text: about 14 fit in 30,000 bytes.
        let rows: Vec<Value> = (0..20).map(|p| row(p, &"x".repeat(2_000))).collect();
        let refs: Vec<&Value> = rows.iter().collect();
        let envelope = json!({"thread": {}, "recentRuns": []});
        let (items, start) = items_within_budget(&envelope, &refs, &[], 2_000, 0, true);
        assert_eq!(items.len(), 20 - start);
        assert!(start > 0);
        assert_eq!(positions(&items).last(), Some(&19));
        let size: usize = items.iter().map(|i| view::json_bytes(i) + 1).sum();
        assert!(size <= READ_RESULT_MAX_BYTES, "{size}");
        // One more row would not fit.
        let next = view::timeline_item(&rows[start - 1], &[], 2_000, 0);
        assert!(size + view::json_bytes(&next) + 1 > READ_RESULT_MAX_BYTES);
        // Paging forward keeps the start.
        let (items, start) = items_within_budget(&envelope, &refs, &[], 2_000, 0, false);
        assert_eq!((positions(&items).first().copied(), start), (Some(0), 0));
        assert!(items.len() < 20);
    }

    #[test]
    fn the_byte_budget_counts_bytes_not_characters() {
        // 3,000 CJK characters are 9,000 bytes; the same 20 rows keep far fewer than by chars.
        let rows: Vec<Value> = (0..20).map(|p| row(p, &"漢".repeat(3_000))).collect();
        let refs: Vec<&Value> = rows.iter().collect();
        let envelope = json!({"thread": {}, "recentRuns": []});
        let (items, _) = items_within_budget(&envelope, &refs, &[], 3_000, 0, true);
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn an_oversized_first_item_is_cut_not_dropped() {
        let rows = [row(0, &"漢".repeat(20_000))];
        let refs: Vec<&Value> = rows.iter().collect();
        let envelope = json!({"thread": {}, "recentRuns": []});
        let (items, start) = items_within_budget(&envelope, &refs, &[], 20_000, 0, true);
        assert_eq!((items.len(), start), (1, 0));
        let item = &items[0];
        assert_eq!(item["textTruncated"], true);
        assert!(view::json_bytes(item) <= READ_RESULT_MAX_BYTES);
        assert_eq!(
            item["nextTextOffset"].as_u64(),
            item["text"].as_str().map(|t| t.chars().count() as u64)
        );
    }
}
