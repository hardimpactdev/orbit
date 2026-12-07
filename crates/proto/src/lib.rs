//! Message types and NATS subjects shared by the Orbit Omega Gateway and agent.

/// Every Orbit Omega NATS subject starts with this prefix, so Omega never collides with the old Orbit.
pub const SUBJECT_PREFIX: &str = "omega";
