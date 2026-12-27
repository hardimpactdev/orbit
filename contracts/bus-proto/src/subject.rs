//! Subjects and patterns. A subject is a name of tokens joined by dots, such as `node.mini.state`. In a pattern `*`
//! stands for one token, and `>` at the end for one or more.

/// The longest subject or pattern.
const MAX_LEN: usize = 256;

fn valid(text: &str, token: impl Fn(&str, bool) -> bool) -> bool {
    let mut tokens = text.split('.').peekable();
    text.len() <= MAX_LEN
        && std::iter::from_fn(|| tokens.next().map(|t| (t, tokens.peek().is_none())))
            .all(|(t, last)| token(t, last))
}

fn literal(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'*' | b'>'))
}

/// Whether `text` names one subject.
#[must_use]
pub fn is_subject(text: &str) -> bool {
    valid(text, |token, _| literal(token))
}

/// Whether `text` is a subject or a pattern of subjects.
#[must_use]
pub fn is_pattern(text: &str) -> bool {
    valid(text, |token, last| {
        literal(token) || token == "*" || (token == ">" && last)
    })
}

/// Whether every subject that `inner` matches is matched by `outer`. `inner` may be a subject itself.
#[must_use]
pub fn covers(outer: &str, inner: &str) -> bool {
    let (mut outer, mut inner) = (outer.split('.'), inner.split('.'));
    loop {
        match (outer.next(), inner.next()) {
            (Some(">"), Some(_)) | (None, None) => return true,
            (Some("*"), Some(token)) if token != ">" => {}
            (Some(one), Some(other)) if one == other => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_covers_only_what_it_matches() {
        for (outer, inner) in [
            ("a.b", "a.b"),
            ("a.*", "a.b"),
            ("a.*", "a.*"),
            ("a.>", "a.b.c"),
            ("a.>", "a.*.c"),
            ("a.>", "a.>"),
            (">", "a"),
        ] {
            assert!(covers(outer, inner), "{outer} {inner}");
        }
        for (outer, inner) in [
            ("a.b", "a.*"),
            ("a.*", "a.>"),
            ("a.*", "a.b.c"),
            ("a.*", "a"),
            ("a.>", "a"),
            ("a.b", "a.B"),
            ("a", "a.b"),
        ] {
            assert!(!covers(outer, inner), "{outer} {inner}");
        }
    }

    #[test]
    fn subjects_and_patterns_have_one_shape() {
        assert!(is_subject("node.mini_1.state") && is_pattern("node.*.state.>"));
        for bad in [
            "",
            ".",
            "a.",
            "a..b",
            "a b",
            "a.ü",
            &"a".repeat(MAX_LEN + 1),
        ] {
            assert!(!is_subject(bad) && !is_pattern(bad), "{bad}");
        }
        assert!(
            !is_subject("a.*") && !is_subject(">") && !is_pattern("a.>.b") && !is_pattern("a*")
        );
    }
}
