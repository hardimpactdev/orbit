//! The live events the conn extension sends, through the Gateway's publish hook (`orbit_extension::live`).

use orbit_extension::live::{self, LiveEvent, PublishError};
use serde_json::json;

/// `conn.profile.updated`: a profile's settings changed. Only that profile's clients receive it, on
/// `<prefix>.profiles.<profile>.conn.profile.updated`, with `{profile_id, version}` as Orbit sent it; a client
/// reads the settings again when `version` is newer than its own.
pub fn profile_updated(profile_id: i64, version: i64) -> LiveEvent {
    LiveEvent::profile(
        profile_id,
        "conn.profile.updated",
        profile_id,
        json!({"profile_id": profile_id, "version": version}),
    )
}

/// Queues [`profile_updated`]. Call it after the profile write commits.
///
/// # Errors
///
/// [`PublishError`] when the Gateway could not queue the event.
pub async fn publish_profile_updated(profile_id: i64, version: i64) -> Result<(), PublishError> {
    live::publish(profile_updated(profile_id, version)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_extension::live::Audience;

    #[test]
    fn a_profile_update_goes_only_to_that_profile() {
        let event = profile_updated(7, 3);
        assert_eq!(event.audience, Audience::Profile(7));
        assert_eq!(
            event.subject("omega"),
            "omega.profiles.7.conn.profile.updated"
        );
        assert_eq!(event.data, json!({"profile_id": 7, "version": 3}));
        assert!(event.is_valid());
    }
}
