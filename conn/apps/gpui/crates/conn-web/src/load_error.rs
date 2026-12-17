//! A page that failed to load, as the host shows it: Chromium's net error code, its name and a
//! plain sentence. Free of CEF types.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// `ERR_ABORTED`: a navigation that was replaced or cancelled. Not an error to show.
pub(crate) const ERR_ABORTED: i32 = -3;

/// A main-frame load that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadError {
    /// The address that failed.
    pub url: String,
    /// Chromium's net error code (negative).
    pub code: i32,
    /// Chromium's own text for the error.
    pub text: String,
}

impl LoadError {
    /// `ERR_NAME_NOT_RESOLVED` and the like.
    #[must_use]
    pub fn name(&self) -> &'static str {
        net_error_name(self.code)
    }

    /// One sentence for the page area.
    #[must_use]
    pub fn message(&self) -> String {
        let host = host_of(&self.url);
        match self.code {
            -105 | -137 => format!("{host}’s server could not be found."),
            -106 => "You are not connected to the internet.".to_owned(),
            -102 => format!("{host} refused to connect."),
            -100 | -101 | -104 | -324 => format!("The connection to {host} was interrupted."),
            -7 | -118 => format!("{host} took too long to respond."),
            -109 | -21 => format!("{host} could not be reached."),
            -220..=-200 => format!("The certificate of {host} is not valid."),
            -310 => format!("{host} redirected too many times."),
            _ => format!("The page at {host} could not be loaded."),
        }
    }
}

/// Why a main-frame page did not load: Chromium's net error, or an HTTP error answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageFailure {
    /// Chromium could not fetch or commit the page: refused, not found, certificate and so on.
    Network(LoadError),
    /// The server answered, with a 4xx or 5xx status.
    Http {
        /// The address that answered.
        url: String,
        /// Its HTTP status.
        status: i32,
    },
}

impl PageFailure {
    /// The address that failed. It may carry query parameters the host must not show.
    #[must_use]
    pub fn url(&self) -> &str {
        match self {
            Self::Network(error) => &error.url,
            Self::Http { url, .. } => url,
        }
    }

    /// One plain sentence for the page area. It names only the host, never the query.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Network(error) => error.message(),
            Self::Http { url, status } => {
                let host = host_of(url);
                match status {
                    404 | 410 => format!("The page at {host} was not found."),
                    401 | 403 => format!("{host} refused access to the page."),
                    500..=599 => format!("{host} had a problem and could not show the page."),
                    _ => format!("{host} could not show the page."),
                }
            }
        }
    }

    /// The technical name under the sentence: `ERR_CONNECTION_REFUSED`, or `HTTP 404`.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Network(error) => error.name().to_owned(),
            Self::Http { status, .. } => format!("HTTP {status}"),
        }
    }
}

/// Whether an HTTP status is an error answer (4xx or 5xx).
#[must_use]
pub fn is_http_error(status: i32) -> bool {
    (400..=599).contains(&status)
}

/// What Chromium said about the main frame, in the order it said it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadSignal {
    /// A new document committed (`on_load_start`).
    Started,
    /// A navigation failed (`on_load_error`), before or after it committed. Only a main-frame
    /// failure other than `ERR_ABORTED` (a cancelled or replaced navigation) counts.
    Failed {
        /// Chromium's error.
        error: LoadError,
        /// Whether the main frame failed, not a sub-frame.
        main_frame: bool,
    },
    /// The document finished loading (`on_load_end`) with this URL and HTTP status.
    Finished {
        /// The main frame's final URL.
        url: String,
        /// Its HTTP status; 0 when there was none.
        status: i32,
    },
}

/// A [`LoadSignal`] stamped with the load attempt that was current when Chromium sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadReport {
    /// [`PageLoadState::attempt`] when the signal fired.
    pub attempt: u64,
    /// What happened.
    pub signal: LoadSignal,
}

/// Stamps Chromium's load callbacks with the attempt current when they fire. Cheap to clone
/// into callbacks that run on CEF threads; [`PageLoadState::begin_attempt`] moves it on.
#[derive(Clone, Debug, Default)]
pub struct LoadStamp(Arc<AtomicU64>);

impl LoadStamp {
    /// `signal`, stamped with the current attempt.
    #[must_use]
    pub fn report(&self, signal: LoadSignal) -> LoadReport {
        LoadReport {
            attempt: self.0.load(Ordering::Acquire),
            signal,
        }
    }
}

/// What a report changed for the page's owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    /// The page loaded; any failure is gone.
    Loaded {
        /// The main frame's final URL.
        url: String,
    },
    /// The page did not load.
    Failed(PageFailure),
}

/// Whether a page's main frame loaded, from Chromium's load callbacks. Free of CEF types, so a
/// host and a test drive it with the same reports.
///
/// The host starts an attempt for each load it asks for (a Retry). Reports from an earlier
/// attempt are late and change nothing. A load end counts only after a document of the same
/// attempt started: Chromium ends its error page for a failure without starting it, and that end
/// can fire after a quick Retry began the next attempt. A net failure holds through that error
/// page, whether or not its start is reported; only a document that starts and finishes with no
/// failure clears it.
#[derive(Clone, Debug, Default)]
pub struct PageLoadState {
    attempt: u64,
    stamp: LoadStamp,
    /// A document of this attempt started.
    started: bool,
    /// A failure arrived since the last committed document started.
    failed_since_start: bool,
    /// A net failure arrived and Chromium's error page for it has not started yet.
    awaiting_error_page: bool,
    /// The committed document is Chromium's error page.
    in_error_page: bool,
    failure: Option<PageFailure>,
}

impl PageLoadState {
    /// The current attempt, to stamp reports with.
    #[must_use]
    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    /// The stamp for this page's load callbacks.
    #[must_use]
    pub fn stamp(&self) -> LoadStamp {
        self.stamp.clone()
    }

    /// Starts a new attempt before the host loads the page again; returns its number. The
    /// failure stays shown until the new attempt answers.
    pub fn begin_attempt(&mut self) -> u64 {
        self.attempt = self.attempt.wrapping_add(1);
        self.stamp.0.store(self.attempt, Ordering::Release);
        self.started = false;
        self.failed_since_start = false;
        self.awaiting_error_page = false;
        self.in_error_page = false;
        self.attempt
    }

    /// Why the page did not load, while it has not.
    #[must_use]
    pub fn failure(&self) -> Option<&PageFailure> {
        self.failure.as_ref()
    }

    /// Takes one report; returns what changed for the owner, or `None` for nothing.
    pub fn apply(&mut self, report: LoadReport) -> Option<LoadOutcome> {
        if report.attempt != self.attempt {
            return None;
        }
        match report.signal {
            LoadSignal::Started => {
                self.started = true;
                self.in_error_page = std::mem::take(&mut self.awaiting_error_page);
                self.failed_since_start = false;
                None
            }
            LoadSignal::Failed { error, main_frame } => {
                if !main_frame || error.code == ERR_ABORTED {
                    return None;
                }
                self.awaiting_error_page = true;
                Some(self.fail(PageFailure::Network(error)))
            }
            LoadSignal::Finished { url, status } => {
                let error_page = !self.started
                    || self.failed_since_start
                    || std::mem::take(&mut self.in_error_page)
                    || std::mem::take(&mut self.awaiting_error_page)
                    || url.starts_with("chrome-error:");
                self.failed_since_start = false;
                if error_page {
                    return None;
                }
                if is_http_error(status) {
                    return Some(self.fail(PageFailure::Http { url, status }));
                }
                self.failure = None;
                Some(LoadOutcome::Loaded { url })
            }
        }
    }

    fn fail(&mut self, failure: PageFailure) -> LoadOutcome {
        self.failed_since_start = true;
        self.failure = Some(failure.clone());
        LoadOutcome::Failed(failure)
    }
}

/// The host of `url`, or the whole text when it has none.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if host.is_empty() { url } else { host }.to_owned()
}

/// Chromium's name for a net error code; `"ERR_UNKNOWN"` for one not listed.
#[must_use]
pub fn net_error_name(code: i32) -> &'static str {
    match code {
        -2 => "ERR_FAILED",
        -3 => "ERR_ABORTED",
        -6 => "ERR_FILE_NOT_FOUND",
        -7 => "ERR_TIMED_OUT",
        -20 => "ERR_BLOCKED_BY_CLIENT",
        -21 => "ERR_NETWORK_CHANGED",
        -27 => "ERR_BLOCKED_BY_RESPONSE",
        -100 => "ERR_CONNECTION_CLOSED",
        -101 => "ERR_CONNECTION_RESET",
        -102 => "ERR_CONNECTION_REFUSED",
        -104 => "ERR_CONNECTION_FAILED",
        -105 => "ERR_NAME_NOT_RESOLVED",
        -106 => "ERR_INTERNET_DISCONNECTED",
        -107 => "ERR_SSL_PROTOCOL_ERROR",
        -109 => "ERR_ADDRESS_UNREACHABLE",
        -118 => "ERR_CONNECTION_TIMED_OUT",
        -130 => "ERR_PROXY_CONNECTION_FAILED",
        -137 => "ERR_NAME_RESOLUTION_FAILED",
        -200 => "ERR_CERT_COMMON_NAME_INVALID",
        -201 => "ERR_CERT_DATE_INVALID",
        -202 => "ERR_CERT_AUTHORITY_INVALID",
        -310 => "ERR_TOO_MANY_REDIRECTS",
        -324 => "ERR_EMPTY_RESPONSE",
        -501 => "ERR_INSECURE_RESPONSE",
        _ => "ERR_UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(url: &str, code: i32) -> LoadError {
        LoadError {
            url: url.to_owned(),
            code,
            text: String::new(),
        }
    }

    fn failed(error: LoadError) -> LoadSignal {
        LoadSignal::Failed {
            error,
            main_frame: true,
        }
    }

    fn report(attempt: u64, signal: LoadSignal) -> LoadReport {
        LoadReport { attempt, signal }
    }

    fn finished(url: &str, status: i32) -> LoadSignal {
        LoadSignal::Finished {
            url: url.to_owned(),
            status,
        }
    }

    #[test]
    fn a_refused_load_holds_through_chromiums_error_page_until_a_retry_loads() {
        let mut state = PageLoadState::default();
        let refused = error("http://127.0.0.1:9/p?token=secret", -102);
        assert_eq!(
            state.apply(report(0, failed(refused.clone()))),
            Some(LoadOutcome::Failed(PageFailure::Network(refused.clone())))
        );
        // The error page Chromium commits for the failure finishes without clearing it.
        assert_eq!(
            state.apply(report(0, finished("chrome-error://x", 0))),
            None
        );
        assert_eq!(state.failure(), Some(&PageFailure::Network(refused)));

        let stamp = state.stamp();
        let early = stamp.report(LoadSignal::Started);
        let retry = state.begin_attempt();
        assert_eq!(stamp.report(LoadSignal::Started).attempt, retry);
        assert_eq!(state.apply(early), None);
        // A late callback of the attempt before the retry changes nothing.
        assert_eq!(state.apply(report(retry - 1, LoadSignal::Started)), None);
        assert_eq!(
            state.apply(report(retry - 1, finished("http://a/", 200))),
            None
        );
        assert!(state.failure().is_some());

        assert_eq!(state.apply(report(retry, LoadSignal::Started)), None);
        assert!(state.failure().is_some(), "shown until the page answers");
        assert_eq!(
            state.apply(report(retry, finished("http://a/", 200))),
            Some(LoadOutcome::Loaded {
                url: "http://a/".to_owned()
            })
        );
        assert_eq!(state.failure(), None);
    }

    #[test]
    fn chromiums_error_page_never_clears_a_failure_in_either_order() {
        let refused = error("http://127.0.0.1:9/", -102);
        // Error, then the error page's start and end.
        let mut state = PageLoadState::default();
        state.apply(report(0, failed(refused.clone())));
        assert_eq!(state.apply(report(0, LoadSignal::Started)), None);
        assert_eq!(
            state.apply(report(0, finished("http://127.0.0.1:9/", 0))),
            None
        );
        assert!(state.failure().is_some());
        // The error page's start, then the error, then its end.
        let mut state = PageLoadState::default();
        state.apply(report(0, LoadSignal::Started));
        state.apply(report(0, failed(refused)));
        assert_eq!(
            state.apply(report(0, finished("http://127.0.0.1:9/", 200))),
            None
        );
        assert!(state.failure().is_some());
        // A page after a 404 page, such as one its link opened, loads normally.
        let mut state = PageLoadState::default();
        state.apply(report(0, LoadSignal::Started));
        state.apply(report(0, finished("http://a/missing", 404)));
        state.apply(report(0, LoadSignal::Started));
        assert_eq!(
            state.apply(report(0, finished("http://a/", 200))),
            Some(LoadOutcome::Loaded {
                url: "http://a/".to_owned()
            })
        );
    }

    #[test]
    fn the_error_pages_end_after_a_quick_retry_does_not_count_as_a_load() {
        let mut state = PageLoadState::default();
        let stamp = state.stamp();
        state.apply(stamp.report(failed(error("http://127.0.0.1:9/", -102))));
        // Retry at once: the failed attempt's error page ends after the new attempt began, so
        // it carries the new stamp. It has no start, so it is not the retried page.
        state.begin_attempt();
        assert_eq!(
            state.apply(stamp.report(finished("http://127.0.0.1:9/", 0))),
            None
        );
        assert!(state.failure().is_some());
        state.apply(stamp.report(LoadSignal::Started));
        assert_eq!(
            state.apply(stamp.report(finished("http://127.0.0.1:9/", 200))),
            Some(LoadOutcome::Loaded {
                url: "http://127.0.0.1:9/".to_owned()
            })
        );
    }

    #[test]
    fn http_errors_fail_and_cancelled_navigations_do_not() {
        let mut state = PageLoadState::default();
        assert_eq!(state.apply(report(0, LoadSignal::Started)), None);
        assert_eq!(
            state.apply(report(0, finished("https://a.test/x", 404))),
            Some(LoadOutcome::Failed(PageFailure::Http {
                url: "https://a.test/x".to_owned(),
                status: 404
            }))
        );
        // A cancelled navigation of the next attempt shows nothing new and clears nothing.
        let next = state.begin_attempt();
        assert_eq!(
            state.apply(report(next, failed(error("https://a.test/", -3)))),
            None
        );
        assert!(state.failure().is_some());

        // A sub-frame's failure is not the page's.
        assert_eq!(
            state.apply(report(
                next,
                LoadSignal::Failed {
                    error: error("https://ads.test/", -105),
                    main_frame: false
                }
            )),
            None
        );
        let mut fresh = PageLoadState::default();
        assert_eq!(
            fresh.apply(report(0, failed(error("https://a.test/", -3)))),
            None
        );
        assert_eq!(fresh.failure(), None);
        fresh.apply(report(0, LoadSignal::Started));
        assert_eq!(
            fresh.apply(report(0, finished("https://a.test/", 500))),
            Some(LoadOutcome::Failed(PageFailure::Http {
                url: "https://a.test/".to_owned(),
                status: 500
            }))
        );
    }

    #[test]
    fn failures_read_plainly_and_name_only_the_host() {
        let http = |status| PageFailure::Http {
            url: "http://127.0.0.1:5000/p?bridge=x&token=secret".to_owned(),
            status,
        };
        assert_eq!(
            http(404).message(),
            "The page at 127.0.0.1:5000 was not found."
        );
        assert_eq!(http(404).detail(), "HTTP 404");
        assert_eq!(
            http(500).message(),
            "127.0.0.1:5000 had a problem and could not show the page."
        );
        assert_eq!(
            http(403).message(),
            "127.0.0.1:5000 refused access to the page."
        );
        assert_eq!(
            http(418).message(),
            "127.0.0.1:5000 could not show the page."
        );
        let refused = PageFailure::Network(error("http://127.0.0.1:5000/?token=secret", -102));
        assert_eq!(refused.message(), "127.0.0.1:5000 refused to connect.");
        assert_eq!(refused.detail(), "ERR_CONNECTION_REFUSED");
        for failure in [http(404), http(500), refused] {
            assert!(!failure.message().contains("secret"));
        }
        assert!(!is_http_error(399) && is_http_error(400) && is_http_error(599));
        assert!(!is_http_error(600) && !is_http_error(0));
    }

    #[test]
    fn codes_have_chromiums_names() {
        assert_eq!(net_error_name(-105), "ERR_NAME_NOT_RESOLVED");
        assert_eq!(net_error_name(-3), "ERR_ABORTED");
        assert_eq!(net_error_name(-9999), "ERR_UNKNOWN");
        assert_eq!(
            error("https://a.test", -106).name(),
            "ERR_INTERNET_DISCONNECTED"
        );
    }

    #[test]
    fn messages_name_the_host() {
        assert_eq!(
            error("https://tweakers.net/nieuws?x=1", -105).message(),
            "tweakers.net’s server could not be found."
        );
        assert_eq!(
            error("http://localhost:3000/", -102).message(),
            "localhost:3000 refused to connect."
        );
        assert_eq!(
            error("https://a.test/", -106).message(),
            "You are not connected to the internet."
        );
        assert_eq!(
            error("https://a.test/", -1234).message(),
            "The page at a.test could not be loaded."
        );
        assert_eq!(
            error("https://expired.test/", -201).message(),
            "The certificate of expired.test is not valid."
        );
    }
}
