//! Storage pool management types shared by the Gateway and the agent.

use serde::{Deserialize, Serialize};

use crate::role_settings::{MIN_RELEASE_POOL_SIZE_BYTES, is_incus_name};

/// Request parameters for [`crate::action::NODE_POOL_EXPAND`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolExpandRequest {
    /// Incus storage pool name on the node. When omitted, defaults to the node's production
    /// release pool (`<prefix>-releases`, usually `orbit-releases`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Target pool size in bytes (must be at least 1 GiB and strictly greater than the current
    /// pool size).
    pub size: u64,
}

/// Validation failure for [`PoolExpandRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolExpandError {
    pub field: &'static str,
    pub message: String,
}

impl std::fmt::Display for PoolExpandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for PoolExpandError {}

impl PoolExpandRequest {
    /// Validates pool name (when provided) and target size minimum.
    ///
    /// # Errors
    ///
    /// Returns [`PoolExpandError`] when `pool` is not a valid Incus pool name or `size` is below
    /// [`MIN_RELEASE_POOL_SIZE_BYTES`].
    pub fn validate(&self) -> Result<(), PoolExpandError> {
        if let Some(pool) = &self.pool
            && !is_incus_name(pool)
        {
            return Err(PoolExpandError {
                field: "pool",
                message: "must be 1 to 63 lowercase letters, digits, or inner hyphens".to_owned(),
            });
        }
        if self.size < MIN_RELEASE_POOL_SIZE_BYTES {
            return Err(PoolExpandError {
                field: "size",
                message: format!("must be at least {MIN_RELEASE_POOL_SIZE_BYTES} bytes (1 GiB)"),
            });
        }
        Ok(())
    }
}

/// Structured result of [`crate::action::NODE_POOL_EXPAND`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolExpandResult {
    /// Name of the expanded Incus storage pool.
    pub pool: String,
    /// Storage driver of the pool (`btrfs`).
    pub driver: String,
    /// Configured pool size in bytes before expansion.
    pub previous_size_bytes: u64,
    /// Configured pool size in bytes after expansion.
    pub new_size_bytes: u64,
    /// Current space used reported by Incus `/resources`, in bytes.
    pub used_bytes: u64,
    /// Current total space reported by Incus `/resources`, in bytes.
    pub total_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_roundtrips_pool_expand_request() {
        let req = PoolExpandRequest {
            pool: Some("orbit-releases".into()),
            size: 10 * 1024 * 1024 * 1024,
        };
        assert_eq!(req.validate(), Ok(()));
        let json = serde_json::to_value(&req).unwrap();
        let decoded: PoolExpandRequest = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, req);

        let default_pool = PoolExpandRequest {
            pool: None,
            size: MIN_RELEASE_POOL_SIZE_BYTES,
        };
        assert_eq!(default_pool.validate(), Ok(()));
    }

    #[test]
    fn rejects_invalid_pool_expand_request() {
        assert_eq!(
            PoolExpandRequest {
                pool: Some("Bad_Pool".into()),
                size: 2 * MIN_RELEASE_POOL_SIZE_BYTES,
            }
            .validate()
            .unwrap_err()
            .field,
            "pool"
        );
        assert_eq!(
            PoolExpandRequest {
                pool: None,
                size: MIN_RELEASE_POOL_SIZE_BYTES - 1,
            }
            .validate()
            .unwrap_err()
            .field,
            "size"
        );
    }
}
