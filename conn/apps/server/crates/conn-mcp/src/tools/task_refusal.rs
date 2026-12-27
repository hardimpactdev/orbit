//! `task_refusal`: the optional object a launch's or first queued send's typed model, effort or repair scope
//! refusal adds beside `code` and `message` in its `OrchestratorMcpFailure`, so a task can show
//! why the Conn Server refused its first turn (`docs/api/task/start.mdx`, "When the Conn Server
//! refuses the model"). Its text is fixed Conn Server wording for the refusal kind: it never holds
//! the request, the prompt, a model or instance name, or a provider's answer. Older callers read
//! `code` and `message` as before.

use serde_json::{Value, json};

/// The longest `task_refusal.message`, in UTF-8 bytes.
pub(crate) const MAX_MESSAGE_BYTES: usize = 512;

/// Which part of a task's selection the Conn Server refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskRefusal {
    /// The provider instance cannot run the selected model.
    Model,
    /// The selected model does not offer the requested reasoning effort.
    Effort,
    /// The repair diff of a review cannot be told from the base branch's own changes.
    RepairScope,
}

impl TaskRefusal {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Model => "model_refused",
            Self::Effort => "effort_refused",
            Self::RepairScope => "repair_scope_refused",
        }
    }

    /// The fixed public explanation for this kind.
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Model => {
                "The Conn Server cannot run the task's model on its provider instance. Choose a model the instance lists as available."
            }
            Self::Effort => {
                "The Conn Server does not accept the task's reasoning effort for its model. Choose an effort the model lists as available."
            }
            Self::RepairScope => {
                "The repair since the last reviewed commit cannot be told from changes of the base branch: a commit is missing, or a merged commit is not on origin's base branch. No review was started or counted. Fetch the base branch in the task instance, then use task:start."
            }
        }
    }

    /// The serialized `task_refusal`, or `None` when its text does not qualify: the error then
    /// goes out unmarked, as any other failure.
    pub(crate) fn to_json(self) -> Option<Value> {
        let message = self.message();
        is_safe_message(message).then(|| json!({"code": self.code(), "message": message}))
    }
}

/// Whether `text` may be a `task_refusal.message`: one nonblank line of printable characters of
/// at most [`MAX_MESSAGE_BYTES`] UTF-8 bytes. Nothing is trimmed or shortened to fit.
pub(crate) fn is_safe_message(text: &str) -> bool {
    text.len() <= MAX_MESSAGE_BYTES
        && !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_safe_refusal_fixed_texts_qualify() {
        for kind in [
            TaskRefusal::Model,
            TaskRefusal::Effort,
            TaskRefusal::RepairScope,
        ] {
            assert_eq!(
                kind.to_json(),
                Some(json!({"code": kind.code(), "message": kind.message()}))
            );
        }
        assert_eq!(TaskRefusal::Model.code(), "model_refused");
        assert_eq!(TaskRefusal::Effort.code(), "effort_refused");
        assert_eq!(TaskRefusal::RepairScope.code(), "repair_scope_refused");
    }

    #[test]
    fn task_safe_refusal_text_bounds() {
        assert!(is_safe_message(&"a".repeat(512)));
        assert!(!is_safe_message(&"a".repeat(513)));
        // Multibyte: 170 three-byte characters and two ASCII bytes make 512 bytes.
        let at_limit = format!("{}ab", "€".repeat(170));
        assert_eq!(at_limit.len(), 512);
        assert!(is_safe_message(&at_limit));
        let over = format!("{}abc", "€".repeat(170));
        assert_eq!(over.len(), 513);
        assert!(!is_safe_message(&over));
        // A character that would cross the limit is not cut: the whole text is refused.
        let crossing = format!("{}€", "a".repeat(510));
        assert_eq!(crossing.len(), 513);
        assert!(!is_safe_message(&crossing));
        for bad in [
            "",
            " ",
            "\t \u{3000}",
            "two\nlines",
            "carriage\rreturn",
            "tab\there",
            "nul\0byte",
            "escape\u{1b}[31m",
            "next\u{85}line",
            "line\u{2028}separator",
            "para\u{2029}graph",
        ] {
            assert!(!is_safe_message(bad), "{bad:?}");
        }
        assert!(is_safe_message("Ünïcödé text is fine."));
    }
}
