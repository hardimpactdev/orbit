//! A failed action's machine-readable code and diagnostic text.

use std::{error::Error, fmt};

use serde::{Deserialize, Serialize};

/// The code for a failure that has no more specific classification.
pub const ACTION_FAILED: &str = "operation.failed";

/// A failure that can travel from an action or a Gateway job to an Operation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionError {
    #[serde(default = "default_code")]
    error_code: String,
    error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_step: Option<String>,
    /// Structured outcome the failure leaves for its Operation's `result`, such as each node's
    /// outcome of a failed converge. Never holds secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Box<serde_json::Value>>,
}

fn default_code() -> String {
    ACTION_FAILED.into()
}

impl ActionError {
    /// Classifies a failure at the point where its cause is known.
    pub fn coded(code: impl Into<String>, detail: impl fmt::Display) -> Self {
        let code = code.into();
        Self::from_parts(format!("{code}: {detail}"), Some(code), None)
    }

    /// Reassembles a failure from separate code, text and phase fields.
    pub fn from_parts(message: String, code: Option<String>, phase: Option<String>) -> Self {
        Self {
            error_code: code.unwrap_or_else(default_code),
            error: message,
            failed_step: phase,
            details: None,
        }
    }

    /// Returns the code clients can branch on.
    pub fn code(&self) -> &str {
        &self.error_code
    }

    /// Returns the text for a human reader.
    pub fn message(&self) -> &str {
        &self.error
    }

    /// Returns the action phase that failed, when one was reported.
    pub fn phase(&self) -> Option<&str> {
        self.failed_step.as_deref()
    }

    /// Reclassifies a failure without changing the diagnostic or phase.
    #[must_use]
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.error_code = code.into();
        self
    }

    /// Records a failed step without changing the diagnostic.
    #[must_use]
    pub fn with_step(mut self, step: &str) -> Self {
        self.failed_step = Some(step.into());
        self
    }

    /// Adds the failed phase without changing the code or an already recorded phase.
    #[must_use]
    pub fn in_phase(mut self, phase: &str) -> Self {
        if self.failed_step.is_none() {
            self.failed_step = Some(phase.into());
        }
        self.error = format!("{phase}: {}", self.error);
        self
    }

    /// Returns the structured outcome the failure carries, if any.
    pub fn details(&self) -> Option<&serde_json::Value> {
        self.details.as_deref()
    }

    /// Attaches a structured outcome without changing the code, text or phase.
    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    /// Changes the diagnostic text while retaining its code and phase.
    #[must_use]
    pub fn map_message(mut self, map: impl FnOnce(String) -> String) -> Self {
        self.error = map(self.error);
        self
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.error)
    }
}

impl Error for ActionError {}

impl From<String> for ActionError {
    fn from(message: String) -> Self {
        Self::from_parts(message, None, None)
    }
}

impl From<&str> for ActionError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
