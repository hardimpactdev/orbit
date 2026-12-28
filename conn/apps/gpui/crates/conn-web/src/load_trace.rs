//! What the trace ([`crate::trace`]) tells of a navigation. An address can be a secret in itself
//! (a signed document, a host page's private path) and Chromium's error text can repeat it, so a
//! line holds neither: only the scheme, which tells a web page from an error page, the frame, and
//! the error's code and name.

use crate::load_error::{LoadError, net_error_name};
use crate::trace::trace_scheme as scheme;

/// Which frame a line is about.
fn frame(main_frame: bool) -> &'static str {
    if main_frame { "main" } else { "child" }
}

/// A request, redirect or worker script the page's policy refused, of `kind`.
pub(crate) fn refused(what: &str, kind: &str, url: &str) -> String {
    format!("{what} refused {kind} scheme={}", scheme(url))
}

/// The owner asked the view to load `url`.
pub(crate) fn load_url(url: &str) -> String {
    format!("load_url scheme={}", scheme(url))
}

/// The main frame is about to load `url`.
pub(crate) fn before_browse(url: &str, user_gesture: i32, is_redirect: i32) -> String {
    format!(
        "on_before_browse scheme={} gesture={user_gesture} redirect={is_redirect}",
        scheme(url)
    )
}

/// The main frame committed `url`, `since` its load began.
pub(crate) fn load_start(url: &str, since: &str) -> String {
    format!("on_load_start scheme={} {since}", scheme(url))
}

/// A frame's navigation failed, `since` the main frame's load began.
pub(crate) fn load_error(error: &LoadError, main_frame: bool, since: &str) -> String {
    format!(
        "on_load_error frame={} scheme={} code={} ({}) {since}",
        frame(main_frame),
        scheme(&error.url),
        error.code,
        net_error_name(error.code)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_lines_hold_no_address_and_no_error_text() {
        const SIGNED: &str = "http://user:synthetic-pass@synthetic-host.test:4000/api/assets/synthetic-signature/document.html?token=synthetic-query#synthetic-fragment";
        let error = LoadError {
            url: SIGNED.to_owned(),
            code: -102,
            text: format!("synthetic-text: could not load {SIGNED}"),
        };
        let lines = [
            (load_url(SIGNED), "load_url scheme=http"),
            (
                refused("redirect", "Fetch", SIGNED),
                "redirect refused Fetch scheme=http",
            ),
            (
                before_browse(SIGNED, 0, 1),
                "on_before_browse scheme=http gesture=0 redirect=1",
            ),
            (load_start(SIGNED, "+3ms"), "on_load_start scheme=http +3ms"),
            (
                load_error(&error, false, "+9ms"),
                "on_load_error frame=child scheme=http code=-102 (ERR_CONNECTION_REFUSED) +9ms",
            ),
            (
                load_error(&error, true, "+?"),
                "on_load_error frame=main scheme=http code=-102 (ERR_CONNECTION_REFUSED) +?",
            ),
        ];
        for (line, expected) in lines {
            assert_eq!(line, expected);
            assert!(!line.contains("synthetic"), "{line}");
        }
        // An address that does not parse is not repeated either.
        assert_eq!(load_url("synthetic-token"), "load_url scheme=?");
        assert_eq!(
            load_start("chrome-error://chromewebdata/", "+1ms"),
            "on_load_start scheme=chrome-error +1ms"
        );
    }
}
