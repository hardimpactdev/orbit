//! Grafana rotation decision logic under the caller's durable role and credential fence.

#[derive(Clone, Copy)]
pub(super) enum Login {
    Admin,
    Unauthorized,
    Indeterminate,
}

pub(super) trait Grafana {
    // A redirect, a transport error, or a successful response for another user is indeterminate.
    async fn pending_login(&mut self) -> Login;

    // Use the active password as both authentication and Grafana's old-password guard.
    // The following login observation settles even a lost PUT response.
    async fn change_password(&mut self);
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Rotation {
    Verified,
    Unconfirmed,
}

/// Only a definite unauthorized response permits a write. The caller must persist the pending
/// generation before invoking this and retain it on an unconfirmed outcome for recovery.
pub(super) async fn rotate(grafana: &mut impl Grafana) -> Rotation {
    match grafana.pending_login().await {
        Login::Unauthorized => grafana.change_password().await,
        Login::Admin => (),
        Login::Indeterminate => return Rotation::Unconfirmed,
    }

    match grafana.pending_login().await {
        Login::Admin => Rotation::Verified,
        Login::Unauthorized | Login::Indeterminate => Rotation::Unconfirmed,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct GrafanaFixture {
        observations: VecDeque<Login>,
        changes: usize,
    }

    impl Grafana for GrafanaFixture {
        async fn pending_login(&mut self) -> Login {
            self.observations.pop_front().unwrap()
        }

        async fn change_password(&mut self) {
            self.changes += 1;
        }
    }

    #[tokio::test]
    async fn rotation_requires_observed_admin_and_never_blindly_retries_a_write() {
        use Login::{Admin, Indeterminate, Unauthorized};
        for (observations, outcome, changes) in [
            (vec![Unauthorized, Admin], Rotation::Verified, 1),
            (vec![Admin, Admin], Rotation::Verified, 0),
            (vec![Unauthorized, Unauthorized], Rotation::Unconfirmed, 1),
            (vec![Unauthorized, Indeterminate], Rotation::Unconfirmed, 1),
            (vec![Admin, Unauthorized], Rotation::Unconfirmed, 0),
            (vec![Indeterminate], Rotation::Unconfirmed, 0),
        ] {
            let mut grafana = GrafanaFixture {
                observations: observations.into(),
                changes: 0,
            };
            assert_eq!(rotate(&mut grafana).await, outcome);
            assert_eq!(grafana.changes, changes);
            assert!(grafana.observations.is_empty());
        }
    }
}
