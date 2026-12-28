//! What the Browser panel gives the project's history: the address the user explicitly opened, and
//! the title of that page once Chromium settles on it. Pure state, so it is tested without a
//! window or Chromium.
//!
//! Conn (`recordVisitForThread`) records the address that was submitted or opened, when it is
//! accepted, whether or not the page loads: a dev server that is down is still one click away.
//! Back, forward, reload, a warm start and a restored tab never record. Redirects and the pages a
//! site sends the user through (an auth callback) are not addresses the user opened, so Chromium's
//! final URL is never recorded. It only supplies a title, and only for the opened address.
//!
//! Whether a visit succeeded is another fact than that an address was opened: the first page that
//! answers it, at that address or where it redirected, confirms it for completion when Chromium
//! finished that page with a success status. The visit belongs to the project it was opened in,
//! whatever project the window shows by then.

use std::time::{SystemTime, UNIX_EPOCH};

use conn_web::{LoadOutcome, LoadReport, LoadSignal, LoadStamp, PageFailure, PageLoadState};
use url::Url;

use super::history::completable_url;

/// `PENDING_MAX_PER_THREAD`: visits kept while the panel's project is not known yet.
const PENDING_MAX: usize = 10;

/// An address the user opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Visit {
    pub(super) url: String,
    /// Unix milliseconds.
    pub(super) at_ms: i64,
    /// The page that loaded for it while the visit waited for the project.
    pub(super) page: Option<String>,
}

/// A visit whose page loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Confirmed {
    pub(super) project_key: String,
    pub(super) environment_hostname: Option<String>,
    pub(super) opened: String,
    /// The page that loaded: the opened address, or where it redirected.
    pub(super) page: String,
    /// Unix milliseconds of the visit.
    pub(super) at_ms: i64,
}

/// The address opened last, and the project it was opened in.
#[derive(Debug)]
struct Opened {
    url: String,
    /// `None` until the app names the project.
    project_key: Option<String>,
    environment_hostname: Option<String>,
    /// Unix milliseconds of opening it, or of asking for it again after it failed.
    at_ms: i64,
    answer: Answer,
}

/// What came of the opened address. A page at the opened address itself answers it as long as none
/// did. A page elsewhere is its redirect only while it is waited for; later ones are links.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Waiting,
    /// No page came: the load failed at this address, or the user went elsewhere.
    Stopped(Option<String>),
    Loaded,
}

/// The loaded page whose title follows, and the title last sent for it.
#[derive(Debug)]
struct Watched {
    /// The document Chromium settled on.
    page_url: String,
    title: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct VisitTracker {
    project_key: Option<String>,
    environment_hostname: Option<String>,
    /// Visits opened before the project was known, oldest first.
    pending: Vec<Visit>,
    /// The address last opened, which the page's title belongs to.
    opened: Option<Opened>,
    /// The opened address a newer one replaced before it was answered: its page can still report.
    overtaken: Option<String>,
    watched: Option<Watched>,
    /// Which of Chromium's load reports belong to the load asked for last.
    load: PageLoadState,
    /// The address the document now loading was committed at, before its scripts could change it.
    committed: Option<String>,
}

impl VisitTracker {
    /// The project the history is kept under, once the app has named it.
    pub(super) fn project_key(&self) -> Option<&str> {
        self.project_key.as_deref()
    }

    pub(super) fn environment_hostname(&self) -> Option<&str> {
        self.environment_hostname.as_deref()
    }

    /// Takes the app's project and environment host. An absent or empty key means the context is
    /// still loading. Returns the visits that waited for the key, oldest first, once it is known.
    pub(super) fn set_context(
        &mut self,
        project_key: Option<String>,
        environment_hostname: Option<String>,
    ) -> Vec<Visit> {
        self.project_key = project_key.filter(|key| !key.is_empty());
        self.environment_hostname = environment_hostname.filter(|host| !host.is_empty());
        if self.project_key.is_some() {
            if let Some(opened) = self.opened.as_mut().filter(|o| o.project_key.is_none()) {
                opened.project_key.clone_from(&self.project_key);
                opened
                    .environment_hostname
                    .clone_from(&self.environment_hostname);
            }
            std::mem::take(&mut self.pending)
        } else {
            Vec::new()
        }
    }

    /// The panel accepted a navigation to `url`. Returns the visit to record now, or `None` for
    /// an address that is not a web page, or one held until the project is known.
    pub(super) fn opened(&mut self, url: &str, at_ms: i64) -> Option<Visit> {
        self.load_asked();
        self.watched = None;
        self.overtaken = self
            .opened
            .take()
            .filter(|opened| opened.answer == Answer::Waiting)
            .and_then(|opened| completable_url(&opened.url));
        if !is_web_url(url) {
            return None;
        }
        self.opened = Some(Opened {
            url: url.to_owned(),
            project_key: self.project_key.clone(),
            environment_hostname: self.environment_hostname.clone(),
            at_ms,
            answer: Answer::Waiting,
        });
        let visit = Visit {
            url: url.to_owned(),
            at_ms,
            page: None,
        };
        if self.project_key.is_some() {
            Some(visit)
        } else {
            self.pending.push(visit);
            if self.pending.len() > PENDING_MAX {
                self.pending.remove(0);
            }
            None
        }
    }

    /// The panel loads an address it was not asked to open: a tab restored at startup or made
    /// again after eviction. Nothing is recorded, and no title follows: there is no opened
    /// address for one to belong to.
    pub(super) fn restored(&mut self) {
        self.load_asked();
        self.opened = None;
        self.watched = None;
    }

    /// The panel asks Chromium for a page: reports of the load before it are late from now on.
    fn load_asked(&mut self) {
        self.committed = None;
        self.load.begin_attempt();
    }

    /// The user goes back or forward: what loads is no answer to the opened address.
    pub(super) fn left(&mut self) {
        self.load_asked();
        if let Some(opened) = self.opened.as_mut()
            && opened.answer == Answer::Waiting
        {
            opened.answer = Answer::Stopped(None);
        }
    }

    /// The user loads `url`, the page they are on, again at `at_ms`. Where the opened address failed, its
    /// visit is waited for again. After a network failure that page is Chromium's error page.
    pub(super) fn retried(&mut self, url: &str, at_ms: i64) {
        self.load_asked();
        let Some(opened) = self.opened.as_mut() else {
            return;
        };
        if opened.answer != Answer::Loaded {
            opened.at_ms = at_ms;
        }
        if let Answer::Stopped(Some(failed)) = &opened.answer
            && (same_address(failed, url) || url.starts_with("chrome-error:"))
        {
            opened.answer = Answer::Waiting;
        }
    }

    /// Stamps the view's load callbacks with the load they answer.
    pub(super) fn load_stamp(&self) -> LoadStamp {
        self.load.stamp()
    }

    /// The main frame committed a new document at `url`. A page can change its address before it
    /// finishes, so this is the address that is asked for and answered.
    pub(super) fn document_started(&mut self, url: &str, report: LoadReport) {
        if report.attempt == self.load.attempt() {
            self.committed = Some(url.to_owned());
        }
        self.load.apply(report);
    }

    /// Takes a failure or the end of a load. Returns the visit it confirms, once per opened address,
    /// when the project is known; a visit that waits for the project remembers its page. The page
    /// is the address its document was committed at. None of the addresses may have something to
    /// hide ([`completable_url`]): the opened one, that one, and the one the page finished with.
    pub(super) fn load_reported(&mut self, report: LoadReport) -> Option<Confirmed> {
        let succeeded = matches!(
            &report.signal,
            LoadSignal::Finished { status, .. } if (200..400).contains(status)
        );
        let outcome = self.load.apply(report)?;
        let opened = self.opened.as_mut()?;
        let (url, finished) = match outcome {
            LoadOutcome::Loaded { url } | LoadOutcome::Failed(PageFailure::Http { url, .. }) => {
                (self.committed.clone()?, url)
            }
            LoadOutcome::Failed(PageFailure::Network(error)) => (error.url.clone(), error.url),
        };
        if !is_web_url(&url) || opened.answer == Answer::Loaded {
            return None;
        }
        let at_opened = same_address(&opened.url, &url);
        if !at_opened
            && (opened.answer != Answer::Waiting
                || self.overtaken.is_some() && completable_url(&url) == self.overtaken)
        {
            return None;
        }
        if !succeeded {
            opened.answer = Answer::Stopped(Some(url));
            return None;
        }
        opened.answer = Answer::Loaded;
        // Chromium hides userinfo from the page's address, so the opened one is checked too.
        completable_url(&opened.url)?;
        completable_url(&finished)?;
        let page = completable_url(&url)?;
        if let Some(project_key) = opened.project_key.clone() {
            return Some(Confirmed {
                project_key,
                environment_hostname: opened.environment_hostname.clone(),
                opened: opened.url.clone(),
                page,
                at_ms: opened.at_ms,
            });
        }
        if let Some(visit) = self
            .pending
            .iter_mut()
            .rfind(|visit| visit.url == opened.url)
        {
            visit.page = Some(page);
        }
        None
    }

    /// The main frame began a new document: the last title no longer belongs to the page.
    pub(super) fn load_started(&mut self) {
        self.watched = None;
    }

    /// The main frame settled on `url` (CEF's `status`; `failed` when CEF reported a load error).
    /// Its title is followed only when it is the address that was opened, by `same_page`.
    pub(super) fn load_finished(
        &mut self,
        url: &str,
        status: i32,
        failed: bool,
        same_page: impl Fn(&str, &str) -> bool,
    ) {
        self.watched = None;
        if failed || status <= 0 || !is_web_url(url) {
            return;
        }
        if self
            .opened
            .as_ref()
            .is_some_and(|opened| same_page(&opened.url, url))
        {
            self.watched = Some(Watched {
                page_url: url.to_owned(),
                title: None,
            });
        }
    }

    /// Whether a settled page waits for its title to be followed.
    pub(super) fn is_watching(&self) -> bool {
        self.watched.is_some() && self.opened_in().is_some()
    }

    /// The project the opened address belongs to, and its environment's host.
    pub(super) fn opened_in(&self) -> Option<(&str, Option<&str>)> {
        let opened = self.opened.as_ref()?;
        Some((
            opened.project_key.as_deref()?,
            opened.environment_hostname.as_deref(),
        ))
    }

    /// The `(opened address, title)` to give the history, once per change. Nothing for another
    /// document, an empty or placeholder title, or while the project is unknown.
    pub(super) fn title_for(&mut self, page_url: &str, title: &str) -> Option<(String, String)> {
        self.opened_in()?;
        let opened = self.opened.as_ref()?.url.clone();
        let watched = self.watched.as_mut()?;
        let title = title.trim();
        if watched.page_url != page_url
            || title.is_empty()
            || is_placeholder_title(page_url, title)
            || watched.title.as_deref() == Some(title)
        {
            return None;
        }
        watched.title = Some(title.to_owned());
        Some((opened, title.to_owned()))
    }
}

/// Unix milliseconds now.
pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Whether `url` is an http(s) address. The scheme is read in any case, as Chromium reads it.
fn is_web_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// Whether two spellings are one address, once Chromium has read them.
fn same_address(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Chromium titles a page without a `<title>` with its address.
fn is_placeholder_title(url: &str, title: &str) -> bool {
    let bare = url.split_once("://").map_or(url, |(_, rest)| rest);
    title == url || title == bare || title == bare.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPENED: &str = "http://localhost:3000";
    const PAGE: &str = "http://localhost:3000/";

    fn ready() -> VisitTracker {
        let mut tracker = VisitTracker::default();
        tracker.set_context(Some("env:/repo".to_owned()), None);
        tracker
    }

    /// Trailing-slash equality, standing in for the history store's page rules.
    fn same(a: &str, b: &str) -> bool {
        a.trim_end_matches('/') == b.trim_end_matches('/')
    }

    #[test]
    fn an_opened_address_is_recorded_when_accepted_before_any_page_loads() {
        let mut tracker = ready();
        assert_eq!(
            tracker.opened(OPENED, 7),
            Some(Visit {
                url: OPENED.to_owned(),
                at_ms: 7,
                page: None,
            })
        );
    }

    #[test]
    fn only_web_addresses_are_recorded() {
        let mut tracker = ready();
        assert_eq!(tracker.opened("about:blank", 1), None);
        assert_eq!(tracker.opened("chrome://version", 1), None);
        assert_eq!(tracker.opened("file:///tmp/a.html", 1), None);
        assert!(tracker.opened("https://example.com/", 1).is_some());
    }

    #[test]
    fn loads_never_record_a_visit() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        // A redirect, a callback page, a back or a reload: the history is not told.
        tracker.load_finished("https://auth.example.com/callback?code=1", 200, false, same);
        assert!(!tracker.is_watching());
    }

    #[test]
    fn a_restored_address_follows_no_title() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        tracker.load_finished(PAGE, 200, false, same);
        assert!(tracker.is_watching());

        // The tab comes back on where its page ended up: nothing is opened, nothing is watched.
        tracker.restored();
        assert!(!tracker.is_watching());
        tracker.load_finished(PAGE, 200, false, same);
        assert!(!tracker.is_watching());
        assert_eq!(tracker.title_for(PAGE, "Dev"), None);

        // The user opening an address afterwards is recorded and follows a title as usual.
        assert!(tracker.opened(OPENED, 2).is_some());
        tracker.load_finished(PAGE, 200, false, same);
        assert_eq!(
            tracker.title_for(PAGE, "Dev"),
            Some((OPENED.to_owned(), "Dev".to_owned()))
        );
    }

    #[test]
    fn visits_wait_for_the_project_and_flush_oldest_first() {
        let mut tracker = VisitTracker::default();
        for at_ms in 0..12 {
            assert_eq!(
                tracker.opened(&format!("https://example.com/{at_ms}"), at_ms),
                None
            );
        }
        // An empty key is a context that is still loading.
        assert!(tracker.set_context(Some(String::new()), None).is_empty());
        assert_eq!(tracker.project_key(), None);
        let flushed = tracker.set_context(Some("env:/repo".to_owned()), Some("host".to_owned()));
        assert_eq!(flushed.len(), PENDING_MAX);
        assert_eq!(flushed.first().map(|visit| visit.at_ms), Some(2));
        assert_eq!(flushed.last().map(|visit| visit.at_ms), Some(11));
        assert_eq!(tracker.environment_hostname(), Some("host"));
        assert!(
            tracker
                .set_context(Some("env:/repo".to_owned()), None)
                .is_empty()
        );
    }

    #[test]
    fn the_title_belongs_to_the_opened_address_and_follows_once_per_change() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        assert!(!tracker.is_watching());
        tracker.load_finished(PAGE, 200, false, same);
        assert!(tracker.is_watching());

        assert_eq!(tracker.title_for(PAGE, " "), None);
        assert_eq!(tracker.title_for("http://other.test/", "Other"), None);
        // The title goes to the address the user opened, not to Chromium's spelling of it.
        assert_eq!(
            tracker.title_for(PAGE, " Dev "),
            Some((OPENED.to_owned(), "Dev".to_owned()))
        );
        assert_eq!(tracker.title_for(PAGE, "Dev"), None);
        assert_eq!(
            tracker.title_for(PAGE, "Dev 2"),
            Some((OPENED.to_owned(), "Dev 2".to_owned()))
        );
    }

    #[test]
    fn a_redirected_page_gets_no_title_and_a_failed_one_neither() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        tracker.load_finished("http://localhost:3000/login", 200, false, same);
        assert_eq!(
            tracker.title_for("http://localhost:3000/login", "Login"),
            None
        );

        tracker.load_finished(PAGE, 0, true, same);
        assert_eq!(tracker.title_for(PAGE, "localhost"), None);
        tracker.load_finished(PAGE, 0, false, same);
        assert!(!tracker.is_watching());
    }

    #[test]
    fn a_page_nobody_opened_has_no_title_to_follow() {
        let mut tracker = ready();
        tracker.load_finished(PAGE, 200, false, same);
        assert!(!tracker.is_watching());
        tracker.opened("about:blank", 1);
        tracker.load_finished(PAGE, 200, false, same);
        assert!(!tracker.is_watching());
    }

    #[test]
    fn a_placeholder_title_is_not_a_title() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        tracker.load_finished(PAGE, 200, false, same);
        assert_eq!(tracker.title_for(PAGE, "localhost:3000"), None);
        assert_eq!(tracker.title_for(PAGE, PAGE), None);
    }

    #[test]
    fn a_title_waits_for_the_project_and_a_new_document_resets_the_page() {
        let mut tracker = VisitTracker::default();
        tracker.opened(OPENED, 1);
        tracker.load_finished(PAGE, 200, false, same);
        assert!(!tracker.is_watching());
        assert_eq!(tracker.title_for(PAGE, "Dev"), None);
        tracker.set_context(Some("env:/repo".to_owned()), None);
        assert!(tracker.title_for(PAGE, "Dev").is_some());

        tracker.load_started();
        assert_eq!(tracker.title_for(PAGE, "Dev 2"), None);
    }

    #[test]
    fn opening_another_address_drops_the_old_page() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        tracker.load_finished(PAGE, 200, false, same);
        tracker.opened("http://localhost:4000", 2);
        assert!(!tracker.is_watching());
        assert_eq!(tracker.title_for(PAGE, "Dev"), None);
    }

    /// The page the report confirms. A document that finishes was committed at the same address.
    fn report(tracker: &mut VisitTracker, signal: LoadSignal) -> Option<String> {
        let report = tracker.load_stamp().report(signal);
        match &report.signal {
            LoadSignal::Started => {
                tracker.document_started("", report);
                return None;
            }
            LoadSignal::Finished { url, .. } if tracker.committed.is_some() => {
                tracker.committed = Some(url.clone());
            }
            _ => {}
        }
        tracker.load_reported(report).map(|visit| visit.page)
    }

    fn finished(url: &str, status: i32) -> LoadSignal {
        LoadSignal::Finished {
            url: url.to_owned(),
            status,
        }
    }

    fn failed(url: &str, code: i32, main_frame: bool) -> LoadSignal {
        LoadSignal::Failed {
            error: conn_web::LoadError {
                url: url.to_owned(),
                code,
                text: String::new(),
            },
            main_frame,
        }
    }

    /// Opens `opened`, then reports a document that started and finished at `page`.
    fn load(tracker: &mut VisitTracker, opened: &str, page: &str, status: i32) -> Option<String> {
        tracker.opened(opened, 1);
        assert_eq!(report(tracker, LoadSignal::Started), None);
        report(tracker, finished(page, status))
    }

    #[test]
    fn only_successful_final_visits_qualify() {
        let mut tracker = ready();
        assert_eq!(
            load(&mut tracker, OPENED, PAGE, 200).as_deref(),
            Some(PAGE),
            "the opened address loaded"
        );

        // Typed or opened only: no page, or one that has not finished.
        tracker.opened(OPENED, 2);
        assert_eq!(report(&mut tracker, LoadSignal::Started), None);

        // A redirect qualifies the page it ends on, once. What the page links to is no answer.
        const LOGIN: &str = "http://localhost:3000/login";
        assert_eq!(
            load(&mut tracker, OPENED, LOGIN, 200).as_deref(),
            Some(LOGIN)
        );
        for page in [LOGIN, "http://localhost:3000/linked"] {
            assert_eq!(report(&mut tracker, LoadSignal::Started), None);
            assert_eq!(report(&mut tracker, finished(page, 200)), None, "{page}");
        }
        // A redirect that ends on an error, and then a link of the error page.
        assert_eq!(load(&mut tracker, OPENED, LOGIN, 500), None);
        report(&mut tracker, LoadSignal::Started);
        assert_eq!(
            report(&mut tracker, finished("http://localhost:3000/linked", 200)),
            None
        );
        // Loaded again where it failed, it is the visit's answer after all. Going back is not.
        tracker.retried(LOGIN, 9);
        report(&mut tracker, LoadSignal::Started);
        assert!(report(&mut tracker, finished(LOGIN, 200)).is_some());
        tracker.opened(OPENED, 2);
        report(&mut tracker, failed(LOGIN, -102, true));
        tracker.retried("chrome-error://chromewebdata/", 9);
        report(&mut tracker, LoadSignal::Started);
        assert!(report(&mut tracker, finished(LOGIN, 200)).is_some());
        tracker.opened(OPENED, 2);
        tracker.left();
        report(&mut tracker, LoadSignal::Started);
        assert_eq!(report(&mut tracker, finished(LOGIN, 200)), None);
        // HTTP errors, and an answer without a status.
        for status in [400, 404, 500, 503, 0, -1] {
            assert_eq!(load(&mut tracker, OPENED, PAGE, status), None, "{status}");
        }
        // Network and TLS errors, whose error page then finishes at the same address.
        for code in [-102, -201] {
            tracker.opened(OPENED, 3);
            assert_eq!(report(&mut tracker, failed(PAGE, code, true)), None);
            assert_eq!(report(&mut tracker, LoadSignal::Started), None);
            assert_eq!(report(&mut tracker, finished(PAGE, 200)), None, "{code}");
        }
        // A subframe's failure is not the page's, and its success is never reported.
        tracker.opened(OPENED, 4);
        report(&mut tracker, LoadSignal::Started);
        report(&mut tracker, failed("https://ad.test/", -102, false));
        assert!(report(&mut tracker, finished(PAGE, 200)).is_some());

        // Callbacks of the load before this one, whichever address they name.
        tracker.opened(OPENED, 5);
        let stamp = tracker.load_stamp();
        let late = [LoadSignal::Started, finished(PAGE, 200)].map(|signal| stamp.report(signal));
        tracker.opened(OPENED, 6);
        let [started, ended] = late;
        tracker.document_started(PAGE, started);
        assert_eq!(tracker.load_reported(ended), None);
        assert_eq!(
            report(&mut tracker, finished(PAGE, 200)),
            None,
            "an end without its start is late too"
        );

        // The page of the address before, whose callbacks fire after this one was asked for, is
        // no redirect of it, and does not use up its answer.
        tracker.opened("http://localhost:3000/before", 6);
        tracker.opened(OPENED, 6);
        report(&mut tracker, LoadSignal::Started);
        let before = finished("http://localhost:3000/before", 200);
        assert_eq!(report(&mut tracker, before), None);
        report(&mut tracker, LoadSignal::Started);
        assert!(report(&mut tracker, finished(LOGIN, 200)).is_some());

        // A restored tab opens nothing.
        tracker.restored();
        report(&mut tracker, LoadSignal::Started);
        assert_eq!(report(&mut tracker, finished(PAGE, 200)), None);

        // A retry of the opened address that works is a success.
        tracker.opened(OPENED, 7);
        report(&mut tracker, failed(PAGE, -102, true));
        tracker.retried(PAGE, 9);
        report(&mut tracker, LoadSignal::Started);
        assert!(report(&mut tracker, finished(PAGE, 200)).is_some());
    }

    #[test]
    fn a_visit_belongs_to_the_project_it_was_opened_in() {
        let mut tracker = ready();
        tracker.opened(OPENED, 1);
        // The window shows another project before the page answers.
        tracker.set_context(Some("env:/other".to_owned()), Some("other-host".to_owned()));
        let stamp = tracker.load_stamp();
        tracker.document_started(PAGE, stamp.report(LoadSignal::Started));
        assert_eq!(
            tracker.load_reported(stamp.report(finished(PAGE, 200))),
            Some(Confirmed {
                project_key: "env:/repo".to_owned(),
                environment_hostname: None,
                opened: OPENED.to_owned(),
                page: PAGE.to_owned(),
                at_ms: 1,
            })
        );
        assert_eq!(tracker.opened_in(), Some(("env:/repo", None)));
    }

    #[test]
    fn a_scheme_and_host_in_capitals_open_the_same_page() {
        let mut tracker = ready();
        for opened in ["HTTPS://Docs.test/Guide", "Https://docs.TEST/Guide"] {
            assert!(tracker.opened(opened, 1).is_some(), "{opened}");
            assert_eq!(
                load(&mut tracker, opened, "https://docs.test/Guide", 200).as_deref(),
                Some("https://docs.test/Guide")
            );
        }
        for opened in [
            "HTTPS://user:pw@Docs.test/Guide",
            "HTTPS://Docs.test/Guide?q=1",
        ] {
            let page = "https://docs.test/Guide";
            assert_eq!(load(&mut tracker, opened, page, 200), None, "{opened}");
        }
        assert_eq!(tracker.opened("FILE:///tmp/a.html", 1), None);
    }

    #[test]
    fn an_address_with_something_to_hide_never_qualifies() {
        let mut tracker = ready();
        for (opened, page) in [
            // Chromium names the page without the userinfo it was opened with.
            ("https://user:pw@a.test/", "https://a.test/"),
            ("https://a.test/?tab=1", "https://a.test/?tab=1"),
            ("https://a.test/?token=synthetic", "https://a.test/"),
            ("https://a.test/#part", "https://a.test/#part"),
            ("https://a.test/reset/x9", "https://a.test/reset/x9"),
            ("https://a.test/", "https://a.test/?tab=1"),
        ] {
            assert_eq!(load(&mut tracker, opened, page, 200), None, "{opened}");
        }
    }

    #[test]
    fn a_page_that_loads_before_the_project_is_known_confirms_its_waiting_visit() {
        let mut tracker = VisitTracker::default();
        tracker.opened("https://a.test/failed", 1);
        assert_eq!(load(&mut tracker, OPENED, PAGE, 200), None);
        let flushed = tracker.set_context(Some("env:/repo".to_owned()), None);
        let pages: Vec<_> = flushed.iter().map(|visit| visit.page.as_deref()).collect();
        assert_eq!(pages, [None, Some(PAGE)]);
    }

    #[test]
    fn a_page_that_cleans_its_address_before_it_finishes_does_not_qualify() {
        const START: &str = "https://a.test/start";
        const WELCOME: &str = "https://a.test/welcome";
        let mut tracker = ready();
        let mut visit = |opened: &str, committed: &str, finish: &str| {
            tracker.opened(opened, 1);
            let stamp = tracker.load_stamp();
            tracker.document_started(committed, stamp.report(LoadSignal::Started));
            tracker
                .load_reported(stamp.report(finished(finish, 200)))
                .map(|visit| visit.page)
        };
        for (opened, committed, finish) in [
            (START, "https://a.test/welcome?tab=1", WELCOME),
            (START, "https://a.test/welcome?token=synthetic", START),
            (START, "https://a.test/welcome#part", WELCOME),
            (START, "https://a.test/reset/x9", WELCOME),
            // The other way around, and an opened address that hides something.
            (START, WELCOME, "https://a.test/welcome?tab=1"),
            (
                "https://a.test/welcome?tab=1",
                "https://a.test/welcome?tab=1",
                WELCOME,
            ),
        ] {
            assert_eq!(
                visit(opened, committed, finish),
                None,
                "{committed} {finish}"
            );
        }
        assert_eq!(visit(START, WELCOME, WELCOME).as_deref(), Some(WELCOME));
        // The document that loaded counts, not a route its script went on to.
        let route = "https://a.test/welcome/tour";
        assert_eq!(visit(START, WELCOME, route).as_deref(), Some(WELCOME));
        assert_eq!(visit(START, START, route).as_deref(), Some(START));
    }
}
