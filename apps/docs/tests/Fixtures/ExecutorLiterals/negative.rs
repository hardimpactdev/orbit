//! Orbit words only where the literal check allows them: bin/check-executor-actions passes this file.
//! Its test CheckExecutorActionsTest places this file in an executor crate's src/. /etc/orbit in a doc comment is no literal.

// A comment may say "/etc/orbit/node" or ORBIT_NODE.
/* A block comment may too, /* nested */ "orbit-instances". */

/// The order names the path; an allowed binary name may stay.
pub(crate) fn read(path: &std::path::Path) -> std::io::Result<(String, &'static str, char)> {
    let raw = r#"a "raw" string without the word"#;
    Ok((std::fs::read_to_string(path)? + raw, "orbit-agent.service", '"'))
}

pub(crate) struct Probe {
    #[cfg(test)]
    script: Option<std::collections::HashMap<String, Vec<u8>>>,
    live: usize,
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_a_fixture() {
        assert_eq!(super::read(std::path::Path::new("/etc/orbit/node")).ok(), None, "ORBIT_NODE and instance-12 are fixtures");
    }
}
