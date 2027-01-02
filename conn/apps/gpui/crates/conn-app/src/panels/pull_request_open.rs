//! Opening one exact pull request in Mission Control: the call its page takes, the answer that
//! proves it, and what a failure says. [`crate::app::ConnMacApp::open_pull_request`] is the one
//! route that uses it.
//!
//! A page's own words never leave here. An error can quote its address, and that can hold the
//! bridge token, so callers and logs get the stable code with Conn's text for it.

use std::collections::HashMap;
use std::fmt;

use conn_state::PanelOwner;
use conn_state::thread_tabs::{Destination, ForgeHost, Repository, WebUrl};
use gpui_kit::{App, AsyncApp, Entity, WeakEntity};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::addons::PanelAddonTool;
use super::web_panel::{
    PAGE_LOAD_WAIT_TIMEOUT, TOOL_CALL_TIMEOUT, ToolCallContextScope, WebPanelHost,
};

const INSPECT: &str = "orbit_inspect";
const NAVIGATE: &str = "orbit_navigate";
const KIND: &str = "pull-request";
const TAB: &str = "pull-requests";
const DEFAULT_HOST: &str = "github.com";

/// One pull request, whatever local project it belongs to, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PullRequestTarget {
    host: ForgeHost,
    repository: Repository,
    number: std::num::NonZeroU64,
}

impl PullRequestTarget {
    /// `None` for anything that names no pull request.
    #[must_use]
    pub(crate) fn new(host: Option<&str>, repository: &str, number: i64) -> Option<Self> {
        let number = u64::try_from(number).ok()?;
        match Destination::pull_request(host.unwrap_or(DEFAULT_HOST), repository, number)? {
            Destination::PullRequest {
                host,
                repository,
                number,
            } => Some(Self {
                host,
                repository,
                number,
            }),
            _ => None,
        }
    }

    /// The pull request a link names: its own host, or its address's when it has none.
    pub(crate) fn from_link(
        host: Option<&str>,
        repository: &str,
        number: i64,
        url: &str,
    ) -> Result<Self, PullRequestFailure> {
        let address = url::Url::parse(url).ok();
        let address = address.as_ref().and_then(|url| {
            let host = url.host_str()?;
            let port = url.port().map(|port| format!(":{port}"));
            Some(format!("{host}{}", port.unwrap_or_default()))
        });
        Self::new(host.or(address.as_deref()), repository, number)
            .ok_or_else(|| PullRequestFailure::new(PullRequestError::Invalid, None))
    }
}

impl fmt::Display for PullRequestTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repository.as_str(), self.number)
    }
}

/// The call that opens one pull request in Mission Control's page.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PullRequestCall {
    pub(crate) target: PullRequestTarget,
    pub(crate) tool: &'static str,
    pub(crate) args: Value,
}

impl PullRequestCall {
    #[must_use]
    pub(crate) fn new(target: PullRequestTarget) -> Self {
        Self::with(INSPECT, target)
    }

    /// The whole call: the contract's fields for `tool`, all from `target`.
    fn with(tool: &'static str, target: PullRequestTarget) -> Self {
        let (property, value) = Self::asks(tool);
        let args = json!({
            property: value,
            "host": target.host.as_str(),
            "repository": target.repository.as_str(),
            "number": target.number,
        });
        Self { target, tool, args }
    }

    /// The property that makes `tool` show pull requests, and its value.
    fn asks(tool: &str) -> (&'static str, &'static str) {
        match tool {
            NAVIGATE => ("tab", TAB),
            _ => ("kind", KIND),
        }
    }

    /// An agent's own call of tool `name`, when it asks for one pull request. Mission Control gets the
    /// contract's fields for it and no others: a filter or section the agent added does not apply to
    /// one pull request. A field that names another one is refused. `None` for any other call, the
    /// overview's included.
    pub(crate) fn of_agent(name: &str, args: &Value) -> Option<Result<Self, PullRequestFailure>> {
        let field = |name: &str| args.get(name).filter(|value| !value.is_null());
        let text = |name: &str| field(name).and_then(Value::as_str);
        let tool = match name {
            INSPECT if text("kind") == Some(KIND) => INSPECT,
            NAVIGATE if text("tab") == Some(TAB) => {
                if field("repository").is_none() && field("number").is_none() {
                    return None;
                }
                NAVIGATE
            }
            _ => return None,
        };
        let host = match field("host") {
            None => Some(None),
            Some(host) => host.as_str().map(Some),
        };
        let target = host
            .and_then(|host| {
                let number = field("number")?.as_i64()?;
                PullRequestTarget::new(host, text("repository")?, number)
            })
            .filter(|target| {
                // `orbit_inspect` takes these to name what it shows.
                let same_id = field("id").is_none_or(|id| id.as_u64() == Some(target.number.get()));
                let same_name = field("name").is_none_or(|name| {
                    let name = name.as_str().unwrap_or_default();
                    name.eq_ignore_ascii_case(target.repository.as_str())
                });
                same_id && same_name
            });
        Some(
            target
                .map(|target| Self::with(tool, target))
                .ok_or_else(|| PullRequestFailure::new(PullRequestError::Invalid, None)),
        )
    }

    /// Whether a page that offers `tools` takes this call. An older Mission Control has the tool
    /// without this kind or tab, and could show something else for it.
    #[must_use]
    pub(crate) fn offered_by(&self, tools: &[PanelAddonTool]) -> bool {
        let (property, value) = Self::asks(self.tool);
        tools
            .iter()
            .find(|tool| tool.name == self.tool)
            .is_some_and(|tool| super::tool_accepts(tool, property, value))
    }

    /// What `answer` reports to the caller, once it proves that exactly this pull request shows.
    pub(crate) fn proven_by(&self, answer: &Value) -> Result<Value, PullRequestFailure> {
        let text = |name: &str| answer.get(name).and_then(Value::as_str);
        let same = |name: &str, wanted: &str| {
            text(name).is_some_and(|answered| answered.eq_ignore_ascii_case(wanted))
        };
        let shows = answer.get("ok") == Some(&Value::Bool(true))
            && text("tab") == Some(TAB)
            && text("kind") == Some(KIND)
            && same("host", self.target.host.as_str())
            && same("repository", self.target.repository.as_str())
            && answer.get("number").and_then(Value::as_u64) == Some(self.target.number.get());
        if !shows {
            return Err(self.failed(PullRequestError::Failed));
        }
        let mut report = Map::new();
        for name in [
            "ok",
            "tab",
            "kind",
            "host",
            "repository",
            "number",
            "projectSlug",
            "title",
            "state",
            "url",
        ] {
            let Some(value) = answer.get(name) else {
                continue;
            };
            let safe =
                name != "url" || value.as_str().is_some_and(|url| WebUrl::new(url).is_some());
            if safe {
                report.insert(name.to_owned(), value.clone());
            }
        }
        Ok(Value::Object(report))
    }

    #[must_use]
    pub(crate) fn failed(&self, error: PullRequestError) -> PullRequestFailure {
        PullRequestFailure::new(error, Some(self.target.clone()))
    }
}

/// Why a pull request did not open: Mission Control's stable codes, which Conn also uses for what
/// goes wrong before and after its call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullRequestError {
    Invalid,
    NotFound,
    NoAccess,
    RateLimited,
    Offline,
    Failed,
    Timeout,
    Superseded,
}

impl PullRequestError {
    const ALL: [Self; 8] = [
        Self::Invalid,
        Self::NotFound,
        Self::NoAccess,
        Self::RateLimited,
        Self::Offline,
        Self::Failed,
        Self::Timeout,
        Self::Superseded,
    ];

    #[must_use]
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Invalid => "pull_request.invalid",
            Self::NotFound => "pull_request.not_found",
            Self::NoAccess => "pull_request.no_access",
            Self::RateLimited => "pull_request.rate_limited",
            Self::Offline => "pull_request.offline",
            Self::Failed => "pull_request.failed",
            Self::Timeout => "pull_request.timeout",
            Self::Superseded => "pull_request.superseded",
        }
    }

    /// What a failed tool call says: the code its first line starts with, after the `Error: ` a
    /// thrown error gets, or that Conn itself gave up waiting.
    #[must_use]
    pub(crate) fn of_call(error: &str) -> Self {
        let line = error.lines().next().unwrap_or_default().trim_start();
        let thrown = line.split_once("Error: ").map_or(line, |(kind, rest)| {
            let named = kind.chars().all(|c| c.is_ascii_alphanumeric());
            if named { rest } else { line }
        });
        let end = thrown
            .find(|c: char| !(c.is_ascii_lowercase() || c == '_' || c == '.'))
            .unwrap_or(thrown.len());
        let code = &thrown[..end];
        Self::ALL
            .into_iter()
            .find(|known| known.code() == code)
            .unwrap_or(if super::web_panel::is_call_timeout(error) {
                Self::Timeout
            } else {
                Self::Failed
            })
    }
}

/// A pull request that did not open, for the panel and for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PullRequestFailure {
    pub(crate) error: PullRequestError,
    message: String,
}

impl PullRequestFailure {
    fn new(error: PullRequestError, target: Option<PullRequestTarget>) -> Self {
        let which = target.map_or_else(|| "the pull request".to_owned(), |pr| pr.to_string());
        let message = match error {
            PullRequestError::Invalid => {
                "This is not a pull request Mission Control can open.".to_owned()
            }
            PullRequestError::NotFound => format!("Mission Control could not find {which}."),
            PullRequestError::NoAccess => format!("Orbit has no access to {which}."),
            PullRequestError::RateLimited => {
                format!("GitHub limits requests right now. Open {which} again in a few minutes.")
            }
            PullRequestError::Offline => {
                format!("Mission Control is offline, so {which} did not open.")
            }
            PullRequestError::Failed => format!("Mission Control could not open {which}."),
            PullRequestError::Timeout => format!("Mission Control took too long to open {which}."),
            PullRequestError::Superseded => {
                format!("Something else was opened before {which} was there.")
            }
        };
        Self { error, message }
    }

    /// This failure for a reason Conn knows better than the page.
    #[must_use]
    pub(crate) fn because(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// What the user reads.
    #[must_use]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

/// What callers get: the stable code, then the text.
impl fmt::Display for PullRequestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error.code(), self.message)
    }
}

/// How long a page that is not there yet may take to load.
const LOAD_WAIT: std::time::Duration = PAGE_LOAD_WAIT_TIMEOUT.saturating_mul(2);

/// What Mission Control showed, or why the pull request is not there.
pub(crate) type Opened = Result<Value, PullRequestFailure>;

/// A Mission Control page that is about to get a [`PullRequestCall`]: it loads, and says what it
/// offers.
pub(crate) struct AskedPage {
    page: WeakEntity<WebPanelHost>,
    tools: oneshot::Receiver<Option<Vec<PanelAddonTool>>>,
    loaded: oneshot::Receiver<()>,
}

impl AskedPage {
    pub(crate) fn new(page: &Entity<WebPanelHost>, cx: &mut App) -> Self {
        let (tools, loaded) = page.update(cx, |page, cx| {
            page.make_page_for_agent(cx);
            if page.page_needs_load() {
                // Nothing else would load it. There is no document that could hold text.
                page.reload(cx);
            }
            (
                page.wait_for_tools(LOAD_WAIT, cx),
                page.wait_for_load(LOAD_WAIT, cx),
            )
        });
        Self {
            page: page.downgrade(),
            tools,
            loaded,
        }
    }

    /// Sends `call` once the page is there, unless `latest` says a later one took its place, and
    /// believes only an answer that proves it.
    pub(crate) async fn open(
        self,
        call: &PullRequestCall,
        latest: impl Fn(&mut AsyncApp) -> bool,
        cx: &mut AsyncApp,
    ) -> Opened {
        // A page that reports no tools in time still gets the call: it answers for itself.
        let offered = self.tools.await.ok().flatten();
        let _ = self.loaded.await;
        let gone = || call.failed(PullRequestError::Superseded);
        if !latest(cx) {
            return Err(gone());
        }
        if offered.is_some_and(|tools| !call.offered_by(&tools)) {
            return Err(call.failed(PullRequestError::Failed).because(
                "This Mission Control cannot open pull requests yet. Update the Orbit panel.",
            ));
        }
        let args = call.args.clone();
        let answer = self.page.update(cx, |page, cx| {
            let any = ToolCallContextScope::Any;
            (!page.is_loading(cx))
                .then(|| page.invoke_tool_with(call.tool, args, TOOL_CALL_TIMEOUT, any, cx))
        });
        let answer = answer
            .map_err(|_| gone())?
            .ok_or_else(|| call.failed(PullRequestError::Timeout))?;
        let answer = answer.await.map_err(|_| gone())?;
        if !latest(cx) {
            return Err(gone());
        }
        match answer {
            Ok(answer) => call.proven_by(&answer),
            Err(error) => Err(call.failed(PullRequestError::of_call(&error))),
        }
    }
}

/// The page a pull request was asked from: its thread, if any, in one profile.
type Page = (Option<i64>, Option<PanelOwner>);

struct Open {
    ticket: u64,
    /// `None` for a link that names no pull request, so there is nothing to try again.
    call: Option<PullRequestCall>,
    failure: Option<PullRequestFailure>,
}

/// The latest pull request asked for in each thread, until it opened.
#[derive(Default)]
pub(super) struct PullRequestOpens {
    last: u64,
    pages: HashMap<Page, Open>,
}

/// One request, to tell whether a later one replaced it.
#[derive(Clone, Debug)]
pub(crate) struct PullRequestTicket {
    page: Page,
    ticket: u64,
}

impl PullRequestOpens {
    /// `call` is the latest in its thread. An older one there is superseded, its failure gone.
    pub(super) fn begin(&mut self, page: Page, call: PullRequestCall) -> PullRequestTicket {
        self.last += 1;
        let ticket = self.last;
        let open = Open {
            ticket,
            call: Some(call),
            failure: None,
        };
        self.pages.insert(page.clone(), open);
        PullRequestTicket { page, ticket }
    }

    /// What was asked for last in `page` names no pull request.
    pub(super) fn refuse(&mut self, page: Page, failure: PullRequestFailure) {
        self.last += 1;
        let open = Open {
            ticket: self.last,
            call: None,
            failure: Some(failure),
        };
        self.pages.insert(page, open);
    }

    pub(super) fn is_latest(&self, ticket: &PullRequestTicket) -> bool {
        self.pages
            .get(&ticket.page)
            .is_some_and(|open| open.ticket == ticket.ticket)
    }

    /// `ticket`, still the latest, ended. A failure stays until it is dismissed or tried again.
    pub(super) fn finish(
        &mut self,
        ticket: &PullRequestTicket,
        failure: Option<PullRequestFailure>,
    ) {
        if !self.is_latest(ticket) {
            return;
        }
        match failure {
            Some(failure) if failure.error != PullRequestError::Superseded => {
                if let Some(open) = self.pages.get_mut(&ticket.page) {
                    open.failure = Some(failure);
                }
            }
            _ => {
                self.pages.remove(&ticket.page);
            }
        }
    }

    /// Why the last one asked for in `page` did not open, with its call to try again.
    pub(super) fn failure(
        &self,
        page: &Page,
    ) -> Option<(Option<&PullRequestCall>, &PullRequestFailure)> {
        let open = self.pages.get(page)?;
        Some((open.call.as_ref(), open.failure.as_ref()?))
    }

    /// Nothing asked for in `page` counts any more.
    pub(super) fn forget(&mut self, page: &Page) {
        self.pages.remove(page);
    }

    /// Thread `owner` is gone, in every profile.
    pub(super) fn forget_owner(&mut self, owner: &PanelOwner) {
        self.pages.retain(|(_, of), _| of.as_ref() != Some(owner));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(host: &str, repository: &str, number: i64) -> PullRequestCall {
        let target = PullRequestTarget::new(Some(host), repository, number).expect("a target");
        PullRequestCall::new(target)
    }

    fn answer() -> Value {
        json!({
            "ok": true, "tab": "pull-requests", "kind": "pull-request", "host": "github.com",
            "repository": "acme/app", "number": 7, "projectSlug": "app", "title": "Fix",
            "state": "open", "url": "https://github.com/acme/app/pull/7",
        })
    }

    #[test]
    fn mission_control_pr_open_sends_exactly_the_contract() {
        let call = call("GitHub.com", "acme/app", 7);
        assert_eq!(call.tool, "orbit_inspect");
        assert_eq!(
            call.args,
            json!({"kind": "pull-request", "host": "github.com", "repository": "acme/app",
                   "number": 7})
        );
        let link = |host, url| PullRequestTarget::from_link(host, "acme/app", 7, url);
        let there = link(None, "https://git.example.test:8443/acme/app/pull/7").expect("a link");
        assert_eq!(there.host.as_str(), "git.example.test:8443");
        let default = link(None, "").expect("github.com stands in");
        assert_eq!(default.host.as_str(), "github.com");
        for (repository, number) in [("acme/app", 0), ("acme/app", -1), ("acme", 7), ("", 7)] {
            let failed = PullRequestTarget::from_link(None, repository, number, "");
            let error = failed.expect_err("no pull request").error;
            assert_eq!(error, PullRequestError::Invalid, "{repository}#{number}");
        }
    }

    #[test]
    fn mission_control_pr_open_reads_an_agents_call() {
        let of = PullRequestCall::of_agent;
        for (tool, args) in [
            ("orbit_inspect", json!({"kind": "task", "id": 7})),
            ("orbit_navigate", json!({"tab": "tasks"})),
            ("orbit_navigate", json!({"tab": "pull-requests"})),
            ("orbit_refresh", json!({"kind": "pull-request"})),
        ] {
            assert!(of(tool, &args).is_none(), "{tool} {args}");
        }
        for (tool, args) in [
            (
                "orbit_inspect",
                json!({"kind": "pull-request", "repository": "acme/app", "number": 7}),
            ),
            (
                "orbit_navigate",
                json!({"tab": "pull-requests", "repository": "acme/app", "number": 7, "query": "x"}),
            ),
        ] {
            let call = of(tool, &args).expect("one pull request").expect("valid");
            let (property, value) = PullRequestCall::asks(tool);
            let exact = json!({property: value, "host": "github.com", "repository": "acme/app",
                               "number": 7});
            assert_eq!(
                (call.tool, call.args),
                (tool, exact),
                "the contract's fields alone"
            );
            assert_eq!(call.target.to_string(), "acme/app#7");
        }
        for args in [
            json!({"kind": "pull-request"}),
            json!({"kind": "pull-request", "repository": "acme/app"}),
            json!({"kind": "pull-request", "repository": "acme/app", "number": "7"}),
            json!({"kind": "pull-request", "repository": "acme/app", "number": 0}),
            json!({"kind": "pull-request", "repository": "acme/app", "number": 7, "host": 1}),
            json!({"kind": "pull-request", "repository": "token=synthetic-marker/x", "number": 7}),
        ] {
            let failed = of("orbit_inspect", &args).expect("a pull request call");
            let text = failed.expect_err("invalid").to_string();
            assert!(text.starts_with("pull_request.invalid: "), "{text}");
            assert!(!text.contains("synthetic-marker"), "{text}");
        }
    }

    #[test]
    fn mission_control_pr_open_needs_the_tool_and_its_kind() {
        let tool = |name: &str, schema: Value| -> PanelAddonTool {
            serde_json::from_value(json!({"name": name, "inputSchema": schema})).expect("a tool")
        };
        let kinds = |kinds: &[&str]| json!({"properties": {"kind": {"enum": kinds}}});
        let call = call("github.com", "acme/app", 7);
        assert!(call.offered_by(&[tool("orbit_inspect", kinds(&["task", "pull-request"]))]));
        assert!(!call.offered_by(&[tool("orbit_inspect", kinds(&["task"]))]));
        assert!(!call.offered_by(&[tool("orbit_navigate", json!({}))]));
        assert!(!call.offered_by(&[]));
    }

    #[test]
    fn mission_control_pr_open_believes_only_the_pull_request_it_asked_for() {
        let call = call("github.com", "acme/app", 7);
        let mut full = answer();
        full["repository"] = json!("Acme/App");
        full["bridge"] = json!("synthetic-marker");
        let report = call.proven_by(&full).expect("the same repository");
        assert_eq!(report["title"], "Fix");
        assert!(!report.to_string().contains("synthetic-marker"), "{report}");
        full["url"] = json!("https://github.com/acme/app/pull/7?token=synthetic-marker");
        let report = call.proven_by(&full).expect("shown all the same");
        assert_eq!(report.get("url"), None);

        for (name, value) in [
            ("ok", json!(false)),
            ("tab", json!("tasks")),
            ("kind", json!("task")),
            ("host", json!("git.example.test")),
            ("repository", json!("other/app")),
            ("number", json!(8)),
            ("number", Value::Null),
        ] {
            let mut other = answer();
            other[name] = value;
            let failure = call.proven_by(&other).expect_err("not that one");
            assert_eq!(failure.error, PullRequestError::Failed, "{name}");
        }
        for nothing in [Value::Null, json!({"ok": true}), json!("ok")] {
            assert!(call.proven_by(&nothing).is_err());
        }
    }

    #[test]
    fn mission_control_pr_open_errors_keep_the_code_and_drop_the_pages_words() {
        let call = call("github.com", "acme/app", 7);
        let secret = "https://mc.test/?bridge=x&token=synthetic-marker";
        for error in PullRequestError::ALL {
            let code = error.code();
            for thrown in [
                format!("Error: {code}: see {secret}\n    at open ({secret}:1:2)"),
                format!("{code}: {secret}"),
                format!("TypeError: {code}"),
            ] {
                let of = PullRequestError::of_call(&thrown);
                assert_eq!(of, error, "{thrown}");
                let failure = call.failed(of);
                let text = format!("{failure} {} {failure:?}", failure.message());
                assert!(
                    text.contains(code) && !text.contains("synthetic-marker"),
                    "{text}"
                );
            }
        }
        for other in [
            "Error: pull_request.new_code: x",
            "Error: the docs mention pull_request.not_found: x",
            "Unknown WebMCP tool: orbit_inspect",
            "",
        ] {
            let of = PullRequestError::of_call(other);
            assert_eq!(of, PullRequestError::Failed, "{other}");
        }
        for late in [
            "Tool call 'orbit_inspect' timed out after 30s",
            "Web panel did not finish loading within 12s.",
        ] {
            assert_eq!(PullRequestError::of_call(late), PullRequestError::Timeout);
        }
    }

    #[test]
    fn mission_control_pr_open_only_the_latest_request_of_a_thread_counts() {
        let page = |thread| (None, Some(PanelOwner::new("env", thread)));
        let mut opens = PullRequestOpens::default();
        let first = opens.begin(page("a"), call("github.com", "acme/app", 7));
        let elsewhere = opens.begin(page("b"), call("github.com", "acme/app", 7));
        let second = opens.begin(page("a"), call("github.com", "acme/lib", 7));
        assert!(!opens.is_latest(&first));
        assert!(opens.is_latest(&second) && opens.is_latest(&elsewhere));

        let failure = call("github.com", "acme/app", 7).failed(PullRequestError::NotFound);
        opens.finish(&first, Some(failure.clone()));
        assert!(opens.failure(&page("a")).is_none(), "it no longer counts");
        opens.finish(&second, Some(failure.clone()));
        let (retry, shown) = opens.failure(&page("a")).expect("shown");
        let retry = retry.expect("to try again");
        assert_eq!(
            (retry.target.to_string().as_str(), shown),
            ("acme/lib#7", &failure)
        );
        let retry = retry.clone();
        assert!(opens.failure(&page("b")).is_none());

        opens.begin(page("a"), retry);
        assert!(
            opens.failure(&page("a")).is_none(),
            "trying again clears it"
        );
        opens.forget_owner(&PanelOwner::new("env", "b"));
        assert!(!opens.is_latest(&elsewhere));
    }
}
