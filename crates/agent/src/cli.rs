//! Command-line argument parsing for `orbit-agent`, run before any daemon startup.

use std::ffi::OsString;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;

/// Exit status for invalid command-line arguments.
pub(crate) const USAGE_EXIT_CODE: u8 = 2;

/// Formatted `--version` / `-V` output for stdout.
pub(crate) fn version_text() -> String {
    format!("orbit-agent {}\n", crate::VERSION)
}

/// Formatted `--help` / `-h` output for stdout.
pub(crate) fn help_text() -> String {
    #[cfg(target_os = "linux")]
    let commands = "\n\
         Commands:\n\
           firewall render [--mode <enforce|coexist>] [--json]\n\
                            Print the planned nftables table without applying it\n\
           firewall restore\n\
                            Load the saved confirmed table. The boot unit runs this before the network starts\n\
           firewall emergency-open [--minutes <1-240>]\n\
                            Accept SSH from anywhere and everything on WireGuard, 60 minutes by default\n\
           firewall emergency-close\n\
                            End the emergency opening now\n";
    #[cfg(target_os = "macos")]
    let commands = "\nCommands:\n  proxy [--state-dir <path>]  Serve the VMPal bridge\n";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let commands = "";
    format!(
        "orbit-agent {}\n\
         Orbit node agent daemon.\n\
         \n\
         Usage:\n\
           orbit-agent [OPTIONS]\n\
         {commands}\
         \n\
         Options:\n\
           -V, --version    Print version and exit\n\
           -h, --help       Print help and exit\n",
        crate::VERSION
    )
}

/// Formats a usage error for stderr.
pub(crate) fn format_usage_error(message: &str) -> String {
    format!("orbit-agent: {message}\nTry 'orbit-agent --help' for more information.\n")
}

/// Cross-platform actions handled before any platform-specific subcommand or daemon startup.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommonAction {
    Version,
    Help,
    Serve,
}

/// Parses common flags (`--version`/`-V`, `--help`/`-h`) and the no-argument daemon invocation.
///
/// Returns `None` when a subcommand or unknown argument is present for the platform parser to
/// classify.
pub(crate) fn parse_common(args: &[OsString]) -> Option<Result<CommonAction, String>> {
    let rest = args.get(1..).unwrap_or_default();
    let Some(first) = rest.first() else {
        return Some(Ok(CommonAction::Serve));
    };
    let flag = first.to_str()?;
    match flag {
        "--version" | "-V" => Some(if rest.len() == 1 {
            Ok(CommonAction::Version)
        } else {
            Err(unexpected_arg(&rest[1]))
        }),
        "--help" | "-h" => Some(if rest.len() == 1 {
            Ok(CommonAction::Help)
        } else {
            Err(unexpected_arg(&rest[1]))
        }),
        _ => None,
    }
}

fn unexpected_arg(arg: &OsString) -> String {
    format!("unexpected argument: {}", arg.to_string_lossy())
}

/// Arguments for `orbit-agent firewall render`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirewallRenderArgs {
    pub mode: Option<orbit_proto::firewall::PolicyMode>,
    pub json: bool,
}

/// Parsed command-line action on Linux.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LinuxAction {
    Common(CommonAction),
    FirewallRender(FirewallRenderArgs),
    FirewallRestore,
    /// `firewall emergency-open` for these minutes, or `firewall emergency-close`.
    FirewallEmergency(Option<u8>),
    Egress(&'static str),
    PkgCachePrepare,
    WireguardBootstrap(Vec<OsString>),
    WireguardUp(Vec<OsString>),
    WireguardDown(Vec<OsString>),
    ZramSwap(Vec<OsString>),
    Proxy(Vec<OsString>),
    AgentInstallSwap(PathBuf),
    NodeRemoveFinish(PathBuf),
}

/// Parses `orbit-agent` arguments on Linux.
#[cfg(target_os = "linux")]
pub(crate) fn parse_linux(args: &[OsString]) -> Result<LinuxAction, String> {
    if let Some(common) = parse_common(args) {
        return common.map(LinuxAction::Common);
    }
    let rest = args.get(1..).unwrap_or_default();
    let mode = rest[0].to_str().ok_or_else(|| unexpected_arg(&rest[0]))?;
    let tail = &rest[1..];
    match mode {
        "firewall" => parse_firewall(tail),
        crate::executor::processes::egress::HOOK => Ok(LinuxAction::Egress(
            crate::executor::processes::egress::HOOK,
        )),
        crate::executor::processes::egress::CLASSIFY => Ok(LinuxAction::Egress(
            crate::executor::processes::egress::CLASSIFY,
        )),
        crate::executor::roles::instances::pkg_cache::MODE => {
            if tail.is_empty() {
                Ok(LinuxAction::PkgCachePrepare)
            } else {
                Err(unexpected_arg(&tail[0]))
            }
        }
        "wireguard-bootstrap" => Ok(LinuxAction::WireguardBootstrap(tail.to_vec())),
        "wireguard-up" => Ok(LinuxAction::WireguardUp(tail.to_vec())),
        "wireguard-down" => Ok(LinuxAction::WireguardDown(tail.to_vec())),
        crate::executor::roles::zram_swap::ARG => Ok(LinuxAction::ZramSwap(tail.to_vec())),
        "proxy" => Ok(LinuxAction::Proxy(tail.to_vec())),
        orbit_agent_tools::agent_install::SWAP_ARG => match tail {
            [plan] => Ok(LinuxAction::AgentInstallSwap(PathBuf::from(plan))),
            _ => Err(format!(
                "usage: orbit-agent {} <plan>",
                orbit_agent_tools::agent_install::SWAP_ARG
            )),
        },
        crate::executor::node_remove::FINISH_ARG => match tail {
            [plan] => Ok(LinuxAction::NodeRemoveFinish(PathBuf::from(plan))),
            _ => Err(format!(
                "usage: orbit-agent {} <plan>",
                crate::executor::node_remove::FINISH_ARG
            )),
        },
        _ => Err(unexpected_arg(&rest[0])),
    }
}

#[cfg(target_os = "linux")]
fn parse_firewall(tail: &[OsString]) -> Result<LinuxAction, String> {
    const USAGE: &str = "usage: orbit-agent firewall render [--mode <enforce|coexist>] [--json]\n       \
                         orbit-agent firewall restore\n       \
                         orbit-agent firewall emergency-open [--minutes <1-240>]\n       \
                         orbit-agent firewall emergency-close";
    let Some(sub) = tail.first() else {
        return Err(USAGE.into());
    };
    let sub_str = sub.to_str().ok_or_else(|| unexpected_arg(sub))?;
    if matches!(sub_str, "--help" | "-h") && tail.len() == 1 {
        return Ok(LinuxAction::Common(CommonAction::Help));
    }
    match (sub_str, &tail[1..]) {
        ("restore" | "emergency-open" | "emergency-close", [flag])
            if flag == "--help" || flag == "-h" =>
        {
            return Ok(LinuxAction::Common(CommonAction::Help));
        }
        ("restore", []) => return Ok(LinuxAction::FirewallRestore),
        ("restore" | "emergency-close", [extra, ..]) => return Err(unexpected_arg(extra)),
        ("emergency-open", rest) => return parse_emergency_open(rest),
        ("emergency-close", []) => return Ok(LinuxAction::FirewallEmergency(None)),
        _ => {}
    }
    if sub_str != "render" {
        return Err(format!("unknown firewall subcommand: {sub_str}\n{USAGE}"));
    }
    let mut mode = None;
    let mut json = false;
    let mut i = 1;
    while i < tail.len() {
        let arg = tail[i].to_str().ok_or_else(|| unexpected_arg(&tail[i]))?;
        if matches!(arg, "--help" | "-h") {
            return Ok(LinuxAction::Common(CommonAction::Help));
        } else if arg == "--json" {
            json = true;
            i += 1;
        } else if let Some(value) = arg.strip_prefix("--mode=") {
            if mode.is_some() {
                return Err("--mode specified more than once".into());
            }
            mode = Some(parse_policy_mode(value)?);
            i += 1;
        } else if arg == "--mode" {
            if mode.is_some() {
                return Err("--mode specified more than once".into());
            }
            let Some(next) = tail.get(i + 1) else {
                return Err("missing value for --mode (expected enforce or coexist)".into());
            };
            let value = next.to_str().ok_or_else(|| unexpected_arg(next))?;
            mode = Some(parse_policy_mode(value)?);
            i += 2;
        } else {
            return Err(unexpected_arg(&tail[i]));
        }
    }
    Ok(LinuxAction::FirewallRender(FirewallRenderArgs {
        mode,
        json,
    }))
}

#[cfg(target_os = "linux")]
fn parse_emergency_open(rest: &[OsString]) -> Result<LinuxAction, String> {
    use crate::executor::firewall::emergency::{DEFAULT_MINUTES, MAX_MINUTES};

    let minutes = match rest {
        [] => return Ok(LinuxAction::FirewallEmergency(Some(DEFAULT_MINUTES))),
        [flag, value] if flag == "--minutes" => value.to_str(),
        [flag] if flag == "--minutes" => return Err("missing value for --minutes".into()),
        [flag] => match flag
            .to_str()
            .and_then(|flag| flag.strip_prefix("--minutes="))
        {
            Some(value) => Some(value),
            None => return Err(unexpected_arg(flag)),
        },
        [flag, _] => return Err(unexpected_arg(flag)),
        [_, _, extra, ..] => return Err(unexpected_arg(extra)),
    };
    minutes
        .and_then(|minutes| minutes.parse::<u8>().ok())
        .filter(|minutes| (1..=MAX_MINUTES).contains(minutes))
        .map(|minutes| LinuxAction::FirewallEmergency(Some(minutes)))
        .ok_or_else(|| format!("--minutes must be a whole number from 1 to {MAX_MINUTES}"))
}

#[cfg(target_os = "linux")]
fn parse_policy_mode(value: &str) -> Result<orbit_proto::firewall::PolicyMode, String> {
    match value {
        "enforce" => Ok(orbit_proto::firewall::PolicyMode::Enforce),
        "coexist" => Ok(orbit_proto::firewall::PolicyMode::Coexist),
        other => Err(format!(
            "invalid --mode value '{other}' (expected enforce or coexist)"
        )),
    }
}

/// Private one-shot entry point for the agent copied into a disposable VM.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderPhase {
    Install,
    Verify,
}

/// The step that failed in the disposable VM. The guest agent exits with its code, and the host, which
/// runs the same build, reports its fixed reason. Nothing else a guest prints reaches an error.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderFailure {
    Guest,
    Approved,
    ConnSignature,
    ConnServer,
    Install,
    Startup,
    Version,
    Providers,
    Restarted,
}

#[cfg(target_os = "macos")]
impl ProviderFailure {
    pub(crate) const ALL: [Self; 9] = [
        Self::Guest,
        Self::Approved,
        Self::ConnSignature,
        Self::ConnServer,
        Self::Install,
        Self::Startup,
        Self::Version,
        Self::Providers,
        Self::Restarted,
    ];

    /// Clear of the codes of a plain failure, a panic, VMPal (124, 125) and signals (above 128).
    pub(crate) fn code(self) -> u8 {
        40 + self as u8
    }

    pub(crate) fn from_code(code: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|f| i32::from(f.code()) == code)
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Guest => "the guest is not a supported macOS VM",
            Self::Approved => "the guest agent got no valid approved provider CLIs",
            Self::ConnSignature => "the guest's Conn Server failed its signature check",
            Self::ConnServer => "the guest's Conn Server is not running as expected",
            Self::Install => "the provider CLI install failed in the guest",
            Self::Startup => "the guest's Conn Server is not set up to use the provider CLIs",
            Self::Version => "the provider CLI version check failed in the guest",
            Self::Providers => "the guest's Conn Server did not confirm the provider CLIs",
            Self::Restarted => "the guest's Conn Server restarted during the refresh",
        }
    }
}

/// Parsed command-line action on macOS.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MacosAction {
    RemoteControlUser,
    DevicesUser,
    ProviderGuest(ProviderPhase),
    Proxy(Option<PathBuf>),
    Common(CommonAction),
    AgentInstallSwap(PathBuf),
}

/// Parses `orbit-agent` arguments on macOS.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
pub(crate) fn parse_macos(args: &[OsString]) -> Result<MacosAction, String> {
    if let Some(common) = parse_common(args) {
        return common.map(MacosAction::Common);
    }
    let rest = args.get(1..).unwrap_or_default();
    let mode = rest[0].to_str().ok_or_else(|| unexpected_arg(&rest[0]))?;
    let tail = &rest[1..];
    if mode == "--remote-control-user" && tail.is_empty() {
        return Ok(MacosAction::RemoteControlUser);
    }
    if mode == "--devices-user" && tail.is_empty() {
        return Ok(MacosAction::DevicesUser);
    }
    if mode == "--provider-template-guest" {
        return match tail {
            [phase] if phase == "install" => Ok(MacosAction::ProviderGuest(ProviderPhase::Install)),
            [phase] if phase == "verify" => Ok(MacosAction::ProviderGuest(ProviderPhase::Verify)),
            _ => Err("invalid template phase".into()),
        };
    }
    if mode == "proxy" {
        return match tail {
            [] => Ok(MacosAction::Proxy(None)),
            [flag, path] if flag == "--state-dir" && PathBuf::from(path).is_absolute() => {
                Ok(MacosAction::Proxy(Some(path.into())))
            }
            _ => Err("usage: orbit-agent proxy [--state-dir <absolute path>]".into()),
        };
    }
    if mode == orbit_agent_tools::agent_install::SWAP_ARG {
        return match tail {
            [plan] => Ok(MacosAction::AgentInstallSwap(PathBuf::from(plan))),
            _ => Err(format!(
                "usage: orbit-agent {} <plan>",
                orbit_agent_tools::agent_install::SWAP_ARG
            )),
        };
    }
    Err(unexpected_arg(&rest[0]))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn parse_other(args: &[OsString]) -> Result<CommonAction, String> {
    if let Some(common) = parse_common(args) {
        return common;
    }
    let rest = args.get(1..).unwrap_or_default();
    Err(unexpected_arg(&rest[0]))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;

    use super::*;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn proxy_job_cli_accepts_proxy_on_macos() {
        assert_eq!(
            parse_macos(&argv(&["orbit-agent", "proxy"])),
            Ok(MacosAction::Proxy(None))
        );
        assert_eq!(
            parse_macos(&argv(&[
                "orbit-agent",
                "proxy",
                "--state-dir",
                "/private/state"
            ])),
            Ok(MacosAction::Proxy(Some("/private/state".into())))
        );
        assert!(parse_macos(&argv(&["orbit-agent", "proxy", "--seed"])).is_err());
    }

    #[test]
    fn macos_parses_version_help_service_args_and_rejects_unknown() {
        // Real LaunchDaemon invocation (`dev.hardimpact.orbit.agent.plist`): no arguments.
        assert_eq!(
            parse_macos(&argv(&["/opt/orbit-agent/current/bin/orbit-agent"])),
            Ok(MacosAction::Common(CommonAction::Serve))
        );
        // One-shot LaunchDaemon swap invocation (`dev.hardimpact.orbit.agent-install.plist`).
        assert_eq!(
            parse_macos(&argv(&[
                "/opt/orbit-agent/v1/bin/orbit-agent",
                orbit_agent_tools::agent_install::SWAP_ARG,
                "/Library/Application Support/Orbit/agent/swap-plan.json",
            ])),
            Ok(MacosAction::AgentInstallSwap(PathBuf::from(
                "/Library/Application Support/Orbit/agent/swap-plan.json"
            )))
        );

        for flag in ["--version", "-V"] {
            assert_eq!(
                parse_macos(&argv(&["orbit-agent", flag])),
                Ok(MacosAction::Common(CommonAction::Version)),
                "flag {flag}"
            );
        }
        for flag in ["--help", "-h"] {
            assert_eq!(
                parse_macos(&argv(&["orbit-agent", flag])),
                Ok(MacosAction::Common(CommonAction::Help)),
                "flag {flag}"
            );
        }

        // Unknown flags, extra trailing arguments, and malformed swap invocations must fail
        // instead of starting a second daemon.
        for bad in [
            argv(&["orbit-agent", "--unknown"]),
            argv(&["orbit-agent", "-x"]),
            argv(&["orbit-agent", "bogus"]),
            argv(&["orbit-agent", "--version", "extra"]),
            argv(&["orbit-agent", "--help", "extra"]),
            argv(&["orbit-agent", orbit_agent_tools::agent_install::SWAP_ARG]),
            argv(&[
                "orbit-agent",
                orbit_agent_tools::agent_install::SWAP_ARG,
                "/tmp/plan.json",
                "extra",
            ]),
        ] {
            assert!(
                parse_macos(&bad).is_err(),
                "macOS parser must reject {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            let non_utf8 = vec![
                OsString::from("orbit-agent"),
                OsString::from_vec(vec![0xff]),
            ];
            assert!(parse_macos(&non_utf8).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_parses_version_help_service_args_and_rejects_unknown() {
        // Real systemd service invocation (`orbit-agent.service`): no arguments.
        assert_eq!(
            parse_linux(&argv(&["/opt/orbit-agent/current/bin/orbit-agent"])),
            Ok(LinuxAction::Common(CommonAction::Serve))
        );

        for flag in ["--version", "-V"] {
            assert_eq!(
                parse_linux(&argv(&["orbit-agent", flag])),
                Ok(LinuxAction::Common(CommonAction::Version)),
                "flag {flag}"
            );
        }
        for flag in ["--help", "-h"] {
            assert_eq!(
                parse_linux(&argv(&["orbit-agent", flag])),
                Ok(LinuxAction::Common(CommonAction::Help)),
                "flag {flag}"
            );
        }

        // Real Linux helper units and transient units.
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "proxy",
                "--listen",
                "10.253.2.1:3128",
                "--cidr",
                "10.253.2.0/24",
            ])),
            Ok(LinuxAction::Proxy(argv(&[
                "--listen",
                "10.253.2.1:3128",
                "--cidr",
                "10.253.2.0/24",
            ])))
        );
        assert!(parse_linux(&argv(&["orbit-agent", "ai-forwarder"])).is_err());
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "wireguard-up",
                "--interface",
                "orbit"
            ])),
            Ok(LinuxAction::WireguardUp(argv(&["--interface", "orbit"])))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "wireguard-down",
                "--interface",
                "orbit"
            ])),
            Ok(LinuxAction::WireguardDown(argv(&["--interface", "orbit"])))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "wireguard-bootstrap",
                "--interface",
                "orbit"
            ])),
            Ok(LinuxAction::WireguardBootstrap(argv(&[
                "--interface",
                "orbit"
            ])))
        );
        assert_eq!(
            parse_linux(&argv(&["orbit-agent", "zram-swap", "start", "1048576"])),
            Ok(LinuxAction::ZramSwap(argv(&["start", "1048576"])))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                crate::executor::roles::instances::pkg_cache::MODE
            ])),
            Ok(LinuxAction::PkgCachePrepare)
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                crate::executor::processes::egress::HOOK
            ])),
            Ok(LinuxAction::Egress(
                crate::executor::processes::egress::HOOK
            ))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                crate::executor::processes::egress::CLASSIFY,
                "[]"
            ])),
            Ok(LinuxAction::Egress(
                crate::executor::processes::egress::CLASSIFY
            ))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                orbit_agent_tools::agent_install::SWAP_ARG,
                "/var/lib/orbit/agent/plan.json"
            ])),
            Ok(LinuxAction::AgentInstallSwap(PathBuf::from(
                "/var/lib/orbit/agent/plan.json"
            )))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                crate::executor::node_remove::FINISH_ARG,
                "/var/lib/orbit/agent/remove.json"
            ])),
            Ok(LinuxAction::NodeRemoveFinish(PathBuf::from(
                "/var/lib/orbit/agent/remove.json"
            )))
        );
        assert_eq!(
            parse_linux(&argv(&["orbit-agent", "firewall", "render"])),
            Ok(LinuxAction::FirewallRender(FirewallRenderArgs {
                mode: None,
                json: false,
            }))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "firewall",
                "render",
                "--mode",
                "enforce"
            ])),
            Ok(LinuxAction::FirewallRender(FirewallRenderArgs {
                mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                json: false,
            }))
        );
        assert_eq!(
            parse_linux(&argv(&[
                "orbit-agent",
                "firewall",
                "render",
                "--mode=coexist",
                "--json"
            ])),
            Ok(LinuxAction::FirewallRender(FirewallRenderArgs {
                mode: Some(orbit_proto::firewall::PolicyMode::Coexist),
                json: true,
            }))
        );
        assert_eq!(
            parse_linux(&argv(&["orbit-agent", "firewall", "render", "--help"])),
            Ok(LinuxAction::Common(CommonAction::Help))
        );
        assert_eq!(
            parse_linux(&argv(&["orbit-agent", "firewall", "restore"])),
            Ok(LinuxAction::FirewallRestore)
        );
        assert_eq!(
            parse_linux(&argv(&["orbit-agent", "firewall", "restore", "-h"])),
            Ok(LinuxAction::Common(CommonAction::Help))
        );
        for (args, minutes) in [
            (&["emergency-open"][..], Some(60)),
            (&["emergency-open", "--minutes", "1"], Some(1)),
            (&["emergency-open", "--minutes=240"], Some(240)),
            (&["emergency-close"], None),
        ] {
            let args = [&["orbit-agent", "firewall"], args].concat();
            assert_eq!(
                parse_linux(&argv(&args)),
                Ok(LinuxAction::FirewallEmergency(minutes)),
                "{args:?}"
            );
        }
        for args in [
            &["emergency-open", "--minutes", "0"][..],
            &["emergency-open", "--minutes", "241"],
            &["emergency-open", "--minutes", "-5"],
            &["emergency-open", "--minutes", "1.5"],
            &["emergency-open", "--minutes="],
            &["emergency-open", "--minutes"],
            &["emergency-open", "60"],
            &["emergency-open", "--minutes", "5", "extra"],
            &["emergency-close", "--minutes", "5"],
            &["restore", "--mode", "enforce"],
        ] {
            let args = [&["orbit-agent", "firewall"], args].concat();
            assert!(parse_linux(&argv(&args)).is_err(), "{args:?}");
        }

        for bad in [
            argv(&["orbit-agent", "--unknown"]),
            argv(&["orbit-agent", "bogus"]),
            argv(&["orbit-agent", "--version", "extra"]),
            argv(&["orbit-agent", "--help", "extra"]),
            argv(&["orbit-agent", "ai-forwarder", "extra"]),
            argv(&["orbit-agent", orbit_agent_tools::agent_install::SWAP_ARG]),
            argv(&["orbit-agent", crate::executor::node_remove::FINISH_ARG]),
            argv(&["orbit-agent", "firewall"]),
            argv(&["orbit-agent", "firewall", "apply"]),
            argv(&["orbit-agent", "firewall", "render", "--mode"]),
            argv(&["orbit-agent", "firewall", "render", "--mode", "strict"]),
            argv(&["orbit-agent", "firewall", "render", "--mode=invalid"]),
            argv(&[
                "orbit-agent",
                "firewall",
                "render",
                "--mode",
                "enforce",
                "--mode",
                "coexist",
            ]),
            argv(&["orbit-agent", "firewall", "render", "--bogus"]),
        ] {
            assert!(
                parse_linux(&bad).is_err(),
                "Linux parser must reject {bad:?}"
            );
        }
    }

    #[test]
    fn version_and_help_text_include_binary_name_and_version() {
        assert_eq!(version_text(), format!("orbit-agent {}\n", crate::VERSION));
        let help = help_text();
        assert!(help.contains("orbit-agent"));
        assert!(help.contains("--version"));
        assert!(help.contains("-V"));
        assert!(help.contains("--help"));
        assert!(help.contains("-h"));
        #[cfg(target_os = "linux")]
        for command in [
            "firewall restore",
            "emergency-open [--minutes <1-240>]",
            "emergency-close",
        ] {
            assert!(help.contains(command), "{help}");
        }
    }
}
