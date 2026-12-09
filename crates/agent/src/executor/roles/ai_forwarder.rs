use super::{Owned, Settings, Step, egress};

fn unit(s: &Settings) -> String {
    format!("{}-ai-forwarder.service", s.prefix)
}

pub(super) fn install(s: &Settings) -> [Step; 2] {
    let unit = unit(s);
    let binary = egress::binary(s);
    let environment = format!("{}/agent.env", s.etc());
    [
        Step::File {
            owned: Owned::root(format!("/etc/systemd/system/{unit}"), 0o644),
            content: format!(
                "# Managed by Orbit.\n[Unit]\nDescription=Orbit model forwarder\n\
                 After=network-online.target incus.service\nWants=network-online.target\nStartLimitIntervalSec=0\n\
                 [Service]\nEnvironmentFile={environment}\nExecStart={binary} ai-forwarder\n\
                 Restart=on-failure\nRestartSec=2\nNoNewPrivileges=yes\nProtectSystem=strict\n\
                 ProtectHome=yes\nPrivateTmp=yes\nCapabilityBoundingSet=\n\
                 [Install]\nWantedBy=multi-user.target\n"
            ),
            check: None,
        },
        Step::Service {
            unit,
            restart_when: vec![binary, environment],
            reload_when: vec![],
        },
    ]
}

pub(super) fn uninstall(s: &Settings) -> [Step; 1] {
    [Step::RemoveUnit { unit: unit(s) }]
}
