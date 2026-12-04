use std::fs::File;
use std::net::Ipv4Addr;
use std::num::NonZeroU32;
use std::os::fd::AsRawFd as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, netns::NamespacePin, Failure, System};

const IP: &str = "/usr/sbin/ip";
const NSENTER: &str = "/usr/bin/nsenter";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VethTarget {
    pub(crate) interface: String,
    pub(crate) ifindex: NonZeroU32,
    pub(crate) namespace: NamespacePin,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Present,
    Absent,
}

pub(crate) enum Network<'a> {
    Host,
    Pinned {
        _held: File,
        argument: String,
        namespace: &'a NamespacePin,
    },
}

impl VethTarget {
    pub(crate) fn open(&self, system: &impl System) -> Result<Network<'_>, Failure> {
        if self.interface.len() > 15
            || !self
                .interface
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            || !self
                .interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(invalid("veth interface"));
        }
        let held = self.namespace.open(system)?;
        let argument = format!("--net=/proc/{}/fd/{}", std::process::id(), held.as_raw_fd());
        Ok(Network::Pinned {
            _held: held,
            argument,
            namespace: &self.namespace,
        })
    }

    pub(crate) fn addresses(
        &self,
        system: &impl System,
        network: &Network<'_>,
    ) -> Result<Vec<Value>, Failure> {
        // A family filter hides links that do not yet have an address in that family.
        let entries = network.json(
            system,
            &[
                "-json",
                "-details",
                "address",
                "show",
                "dev",
                &self.interface,
            ],
        )?;
        let [link] = entries.as_slice() else {
            return Err(conflict());
        };
        if link.get("ifname").and_then(Value::as_str) != Some(&self.interface)
            || link.get("ifindex").and_then(Value::as_u64) != Some(u64::from(self.ifindex.get()))
            || link.get("ifalias").and_then(Value::as_str) != Some(self.namespace.owner())
            || link.pointer("/linkinfo/info_kind").and_then(Value::as_str) != Some("veth")
        {
            return Err(conflict());
        }
        link.get("addr_info")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(failed)
    }
}

impl Network<'_> {
    fn command(&self, args: &[&str]) -> Vec<String> {
        let mut command_args = match self {
            Self::Host => vec![IP.to_owned()],
            Self::Pinned { argument, .. } => {
                [NSENTER, argument, "--", IP].map(str::to_owned).to_vec()
            }
        };
        command_args.extend(args.iter().map(|arg| (*arg).to_owned()));
        command_args
    }

    pub(crate) fn json(&self, system: &impl System, args: &[&str]) -> Result<Vec<Value>, Failure> {
        let output = system
            .exec_bounded(3, &self.command(args), 32 * 1024)
            .map_err(|_| failed())?;
        if output.code != Some(0) {
            return Err(failed());
        }
        serde_json::from_slice(&output.stdout).map_err(|_| failed())
    }

    pub(crate) fn write(&self, system: &impl System, args: &[&str]) -> Result<(), Failure> {
        let output = system
            .exec_bounded(3, &self.command(args), 4 * 1024)
            .map_err(|_| failed())?;
        if output.code != Some(0) {
            return Err(failed());
        }
        Ok(())
    }

    pub(crate) fn still(&self, system: &impl System) -> Result<(), Failure> {
        match self {
            Self::Host => Ok(()),
            Self::Pinned { namespace, .. } => namespace.still(system),
        }
    }
}

pub(crate) fn unicast(address: Ipv4Addr) -> bool {
    !address.is_unspecified() && !address.is_multicast() && !address.is_broadcast()
}

fn conflict() -> Failure {
    Failure::new(
        "ipv4.interface_conflict",
        "IPv4 interface identity does not match the admitted veth",
    )
}

pub(crate) fn failed() -> Failure {
    Failure::new(
        "ipv4.command_failed",
        "cannot observe or converge the IPv4 resource",
    )
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use serde_json::json;

    use super::*;

    struct EmptyVeth;

    impl System for EmptyVeth {
        fn root(&self) -> &Path {
            Path::new("/")
        }

        fn run(&self, _: u32, _: &[String]) -> Result<String, String> {
            Err("unexpected command".to_owned())
        }

        fn status(&self, _: u32, _: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
            Err("unexpected status".to_owned())
        }

        fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
            Err("unexpected change".to_owned())
        }

        fn run_clean(&self, _: Duration, _: &[String]) -> Result<String, String> {
            Err("unexpected clean command".to_owned())
        }

        fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
            Err("unexpected blob".to_owned())
        }

        fn exec_bounded(&self, _: u32, argv: &[String], _: usize) -> Result<crate::Exit, String> {
            if argv != [IP, "-json", "-details", "address", "show", "dev", "vp0"] {
                return Err(format!("unexpected ip command: {argv:?}"));
            }
            Ok(crate::Exit {
                code: Some(0),
                stdout: json!([{
                    "ifname": "vp0", "ifindex": 11, "ifalias": "a".repeat(64),
                    "linkinfo": {"info_kind": "veth"}, "addr_info": [],
                }])
                .to_string()
                .into_bytes(),
                stderr: vec![],
            })
        }
    }

    #[test]
    fn ipv4_address_read_qualifies_an_owned_veth_without_addresses() {
        let target: VethTarget = serde_json::from_value(json!({
            "interface": "vp0", "ifindex": 11,
            "namespace": {"path": "/run/probes/slot/pin", "owner": "a".repeat(64), "device": 3, "inode": 4},
        })).expect("typed target");
        assert_eq!(
            target
                .addresses(&EmptyVeth, &Network::Host)
                .expect("owned empty veth"),
            Vec::<Value>::new()
        );
    }
}
