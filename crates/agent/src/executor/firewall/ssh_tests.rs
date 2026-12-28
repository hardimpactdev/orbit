use super::*;

/// A folder with these files, as `/etc/ssh`.
fn etc(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

fn listens(files: &[(&str, &str)]) -> Vec<u16> {
    emergency_ports(etc(files).path(), None)
}

#[test]
fn ports_are_those_sshd_listens_on_for_others() {
    let config = |text: &str| listens(&[("sshd_config", text)]);
    assert_eq!(listens(&[]), [22]);
    for (text, ports) in [
        ("PermitRootLogin no\n# Port 9999\n", &[22][..]),
        (
            "Port 2222\n  port   2200 # custom\nPort=2201\nPort = \"2202\"\n",
            &[2200, 2201, 2202, 2222],
        ),
        ("Port 0\nPort invalid\nPort\n", &[22]),
        // An address with a port listens there and nowhere else. Without one it listens on the ports.
        (
            "ListenAddress 0.0.0.0:2222\nListenAddress [::]:2222\n",
            &[2222],
        ),
        ("Port 2200\nListenAddress 0.0.0.0:2222\n", &[2222]),
        (
            "ListenAddress 192.0.2.1\nPort 2200\nListenAddress 192.0.2.2:2222\n",
            &[2200, 2222],
        ),
        ("ListenAddress 0.0.0.0\nListenAddress ::\n", &[22]),
        (
            "ListenAddress 2001:db8::1\nListenAddress [2001:db8::2]\n",
            &[22],
        ),
        (
            "listenaddress=ssh.example:2225\nListenAddress \"[2001:db8::1]:2224\" rdomain x\n",
            &[2224, 2225],
        ),
        // Nobody else reaches these.
        (
            "ListenAddress 127.0.0.1:8080\nListenAddress [::1]:8081\nListenAddress localhost:8082\n",
            &[],
        ),
        (
            "ListenAddress 127.0.0.1:8080\nListenAddress 192.0.2.1:2222\n",
            &[2222],
        ),
        // `sshd` refuses a port inside a Match block.
        (
            "Port 2222\nMatch User git\n  Port 8080\n  Include more\n",
            &[2222],
        ),
    ] {
        assert_eq!(config(text), ports, "{text}");
    }
}

/// `sshd` reads what `Include` names. Another profile in the same folder is no SSH, whatever it holds.
#[test]
fn only_included_files_count() {
    let profile = (
        "sshd_config.d/alternate.conf",
        "ListenAddress 0.0.0.0:8080\n",
    );
    let active = ("sshd_config.d/site-a.conf", "ListenAddress 0.0.0.0:2222\n");
    let selective = (
        "sshd_config",
        "Include /etc/ssh/none sshd_config.d/site-*.conf\n",
    );
    let dir = etc(&[selective, active, profile]);
    assert_eq!(emergency_ports(dir.path(), None), [2222]);
    assert_eq!(floor_ports(dir.path(), None), [22, 2222]);
    assert_eq!(emergency_ports(dir.path(), Some(2300)), [2222, 2300]);
    // Without any Include none of them counts.
    let port = (
        "sshd_config.d/port.conf",
        "Port 2400\nListenAddress 0.0.0.0:8081\n",
    );
    let dir = etc(&[active, profile, port]);
    assert_eq!(emergency_ports(dir.path(), None), [22]);
    assert_eq!(floor_ports(dir.path(), None), [22]);
    let all = ("sshd_config", "Include sshd_config.d/*.conf\n");
    assert_eq!(listens(&[all, active, profile]), [2222, 8080]);
}

/// The cases of OpenSSH's own `argv_split`, and the keyword before them.
#[test]
fn a_line_is_split_as_sshd_splits_it() {
    let split = |line: &str| words(line).map(|words| words.join("|"));
    for (line, expected) in [
        (r"Include a\ b.conf c", "Include|a b.conf|c"),
        (r#"Include "a b.conf" 'c d'"#, "Include|a b.conf|c d"),
        (r#"Include site" "a.conf"#, "Include|site a.conf"),
        (r#"Include "a"'b'c"#, "Include|abc"),
        (r#"Include \"a \'b \\c"#, r#"Include|"a|'b|\c"#),
        (r#"Include "a\ b" "c\"d" 'e\'f'"#, r#"Include|a\ b|c"d|e'f"#),
        (r"Include a\*b\", r"Include|a\*b\"),
        (r"Include a\\ b", r"Include|a\|b"),
        // A comment starts with a word only.
        ("Include a#b #c d", "Include|a#b"),
        ("Include#a b", "Include#a|b"),
        ("Include '#a' \\#b", r"Include|#a|\#b"),
        ("Include \"\" a", "Include||a"),
        ("\t Include\t=\ta=b\t\r\u{c}", "Include|a=b"),
        ("\"Port\" 22", "Port|22"),
        ("Port=22", "Port|22"),
        ("  # Port 22", ""),
        ("", ""),
    ] {
        assert_eq!(split(line).as_deref(), Some(expected), "{line}");
    }
    // `sshd` refuses these.
    for line in ["Include \"a b", "Include a'", "\"Include a"] {
        assert_eq!(split(line), None, "{line}");
    }
}

#[test]
fn an_included_name_with_an_escaped_blank_counts_and_its_sibling_does_not() {
    let active = ("sshd_config.d/site active.conf", "Port 2222\n");
    let sibling = ("sshd_config.d/site other.conf", "Port 8080\n");
    for (include, ports) in [
        (r"sshd_config.d/site\ active.conf", &[2222][..]),
        (r"sshd_config.d/site\ a*.conf", &[2222]),
        (r"'sshd_config.d/site active'.conf", &[2222]),
        // Inside quotes it is a backslash, which `glob` takes away.
        (r#""sshd_config.d/site\ active.conf""#, &[2222]),
        // `glob` takes the star as it is.
        (r"sshd_config.d/site\ \*.conf", &[22]),
        ("sshd_config.d/site active.conf", &[22]),
        (r"sshd_config.d/*\ [[:lower:]]*.conf", &[2222, 8080]),
    ] {
        let main = format!("Include {include}\n");
        let found = listens(&[("sshd_config", &main), active, sibling]);
        assert_eq!(found, ports, "{include}");
    }
}

#[test]
fn a_comment_in_another_encoding_hides_no_port() {
    let dir = etc(&[]);
    let config = b"# r\xe9seau\nPort 2222\n";
    fs::write(dir.path().join("sshd_config"), config).unwrap();
    assert_eq!(emergency_ports(dir.path(), None), [2222]);
}

#[test]
fn an_include_is_expanded_as_sshd_does_and_a_loop_ends() {
    let class = "Include class/[0-8]?-[!x].conf\n";
    assert_eq!(
        listens(&[
            (
                "sshd_config",
                &format!(
                    "Include site/*/ssh-?.conf \"with blank\" missing/*\nInclude sshd_config\n{class}"
                )
            ),
            ("site/a/ssh-1.conf", "Port 2301\n"),
            ("site/b/ssh-2.conf", "Port 2302\nInclude nested\n"),
            ("site/b/ssh-22.conf", "Port 8080\n"),
            ("site/b/.ssh-3.conf", "Port 8081\n"),
            ("nested", "Port 2303\n"),
            ("with blank", "Port 2304\n"),
            ("class/10-a.conf", "Port 2305\n"),
            ("class/90-a.conf", "Port 8082\n"),
            ("class/10-x.conf", "Port 8083\n"),
        ]),
        [2301, 2302, 2303, 2304, 2305]
    );
}
