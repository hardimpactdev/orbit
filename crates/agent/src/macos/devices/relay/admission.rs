//! Who may use the relay: the Hub's signed token, checked and spent in one step, and the grant it stands on.
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    sync::PoisonError,
    time::{SystemTime, UNIX_EPOCH},
};

use orbit_proto::{
    device_relay::DeviceScope,
    remote_control::{CLOCK_SKEW_SECS, DeviceClaims, verify_device},
};
use tokio::{sync::watch, time::Instant};

use super::super::{Access, Endpoints};
use super::{AGENTS, Refused, Relay, SCOPE, TOKEN, UNAVAILABLE};

/// What a request asks of its token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::macos::devices) enum Need {
    /// The typed connection, which checks each operation against the scope itself.
    Typed,
    /// Watch a device through the engine's own streams. No agent does.
    Watch,
    /// Control a device through them.
    Control,
}

impl Need {
    fn met_by(self, scope: DeviceScope) -> bool {
        match self {
            Self::Typed => true,
            Self::Watch => matches!(scope, DeviceScope::Read | DeviceScope::Operate),
            Self::Control => scope == DeviceScope::Operate,
        }
    }
}

/// The nonces of accepted tokens, each kept until its token has expired for every check.
pub(super) type Spent = HashMap<String, i64>;

/// What an admitted connection may use.
#[derive(Clone)]
pub(super) struct Grant {
    pub(super) scope: DeviceScope,
    pub(super) endpoints: Endpoints,
}

/// One admission, and everything it rests on.
pub(in crate::macos::devices) struct Permit {
    peer: Ipv4Addr,
    granted: Access,
    grant: Grant,
    access: watch::Receiver<Option<Access>>,
    endpoints: watch::Receiver<Option<Endpoints>>,
    refusals: watch::Receiver<HashMap<Ipv4Addr, Instant>>,
}

fn unix(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

impl Relay {
    /// Admits one request or stream of `peer`. Every check and the token's single use are one step, so of two uses at the
    /// same time only one gets through. A token a check refuses stays unspent.
    pub(in crate::macos::devices) fn admit(
        &self,
        token: Option<&str>,
        peer: Ipv4Addr,
        need: Need,
    ) -> Result<Permit, Refused> {
        let mut spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        let (permit, claims) = self.check(&spent, token, peer, need)?;
        let now = unix(SystemTime::now());
        spent.retain(|_, exp| now <= exp.saturating_add(CLOCK_SKEW_SECS));
        spent.insert(claims.jti, claims.exp);
        Ok(permit)
    }

    /// Whether [`Self::admit`] would admit it now. The token stays unspent.
    ///
    /// # Errors
    /// As there.
    pub(super) fn would_admit(
        &self,
        token: Option<&str>,
        peer: Ipv4Addr,
        need: Need,
    ) -> Result<(), Refused> {
        let spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        self.check(&spent, token, peer, need).map(drop)
    }

    /// Every check of an admission, given the tokens used before.
    ///
    /// A token that may be older than the current grant is refused, whether Simulators or agents went off and on again or
    /// this Agent restarted and forgot which tokens it had accepted. The Hub's clock may run [`CLOCK_SKEW_SECS`] ahead and
    /// counts whole seconds, so only a token issued later than that is certainly newer. A client that is refused in those
    /// first seconds asks for another token.
    fn check(
        &self,
        spent: &Spent,
        token: Option<&str>,
        peer: Ipv4Addr,
        need: Need,
    ) -> Result<(Permit, DeviceClaims), Refused> {
        let refuse = |why: &dyn std::fmt::Display| {
            tracing::info!(%peer, %why, "device token refused");
            TOKEN
        };
        // Followed from before the checks, so nothing that changes after them is missed.
        let access = self.devices.access();
        let endpoints = self.devices.endpoints();
        let refusals = self.peers.refusals().map_err(|err| {
            tracing::warn!(%err, "cannot read whom the device relay refuses");
            UNAVAILABLE
        })?;
        let granted = access.borrow().clone().ok_or(UNAVAILABLE)?;
        let now = unix(SystemTime::now());
        let claims = verify_device(
            token.ok_or(TOKEN)?,
            &granted.identity.hub_key,
            &granted.identity.target.node,
            now,
        )
        .map_err(|why| refuse(&why))?;
        if claims.wireguard_ip.parse() != Ok(peer) {
            return Err(refuse(&"it names another viewer"));
        }
        if refused(&refusals, peer) {
            return Err(refuse(&"the viewer's access was revoked"));
        }
        let since = if claims.scope == DeviceScope::Agent {
            granted.agents_since.ok_or(AGENTS)?
        } else {
            granted.since
        };
        if claims.iat <= unix(since).saturating_add(CLOCK_SKEW_SECS) {
            return Err(refuse(&"it may be older than the grant"));
        }
        if !need.met_by(claims.scope) {
            return Err(SCOPE);
        }
        if spent.contains_key(&claims.jti) {
            return Err(refuse(&"it was used before"));
        }
        let services = endpoints.borrow().clone().ok_or(UNAVAILABLE)?;
        let permit = Permit {
            peer,
            granted,
            grant: Grant {
                scope: claims.scope,
                endpoints: services,
            },
            access,
            endpoints,
            refusals,
        };
        Ok((permit, claims))
    }
}

fn refused(refusals: &watch::Receiver<HashMap<Ipv4Addr, Instant>>, peer: Ipv4Addr) -> bool {
    let refusals = refusals.borrow();
    refusals
        .get(&peer)
        .is_some_and(|until| *until > Instant::now())
}

impl Permit {
    pub(super) fn grant(&self) -> Grant {
        self.grant.clone()
    }

    fn holds(&self) -> bool {
        let same = |now: &Access| {
            now.identity == self.granted.identity
                && now.since == self.granted.since
                && (self.grant.scope != DeviceScope::Agent
                    || now.agents_since == self.granted.agents_since)
        };
        self.access.borrow().as_ref().is_some_and(same)
            && self.endpoints.borrow().as_ref() == Some(&self.grant.endpoints)
            && !refused(&self.refusals, self.peer)
    }

    /// Resolves once the connection may not go on.
    pub(super) async fn ended(mut self) {
        while self.holds() {
            let changed = tokio::select! {
                changed = self.access.changed() => changed,
                changed = self.endpoints.changed() => changed,
                changed = self.refusals.changed() => changed,
            };
            if changed.is_err() {
                return;
            }
        }
    }
}
