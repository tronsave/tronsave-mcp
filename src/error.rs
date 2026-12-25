//! Error envelope shared by tools and transports.
use serde_json::{Value, json};
use std::borrow::Cow;

type Text = Cow<'static, str>;

#[derive(Debug, Clone)]
pub struct AppError {
    pub message: Text,
    pub status: u16,
    pub code: Text,
    /// Whether repeating the exact same call later can reasonably succeed.
    pub retryable: Option<bool>,
    /// One actionable next step for the calling agent.
    pub hint: Option<Text>,
}

impl AppError {
    pub fn new(message: impl Into<Text>, status: u16, code: impl Into<Text>) -> Self {
        AppError { message: message.into(), status, code: code.into(), retryable: None, hint: None }
    }
    pub fn retryable(mut self, yes: bool) -> Self {
        self.retryable = Some(yes);
        self
    }
    pub fn hint(mut self, hint: impl Into<Text>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Whether a write that failed this way may have been applied: it was sent, and no answer said
    /// that TronSave refused it.
    fn outcome_unknown(&self) -> bool {
        match &*self.code {
            "UPSTREAM_TIMEOUT" | "UPSTREAM_UNREACHABLE" | "GRAPHQL_NO_DATA" | "WRITE_RESPONSE_UNEXPECTED" => true,
            "GRAPHQL_HTTP_ERROR" | "REST_ERROR" => self.status >= 500,
            code => code.ends_with("_EMPTY"),
        }
    }
}

const UNKNOWN_OUTCOME_HINT: &str = "The write may or may not have been applied. Do NOT repeat it; verify the current state with a read tool (e.g. `tronsave_list_orders` / `tronsave_get_order`) first.";

#[derive(Debug, Clone)]
pub enum Error {
    App(AppError),
    /// The session store failed. Carries the driver's message for logs only.
    Store(String),
    /// Anything unexpected; clients only see a generic message.
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl From<AppError> for Error {
    fn from(e: AppError) -> Self {
        Error::App(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::App(e) => f.write_str(&e.message),
            Error::Store(m) | Error::Internal(m) => f.write_str(m),
        }
    }
}

/// Machine-readable error returned to agents (`isError: true`).
pub struct ToolErrorPayload {
    pub code: Text,
    pub message: Text,
    pub retryable: bool,
    pub hint: Option<Text>,
}

impl ToolErrorPayload {
    /// `mutating` flips the default retry advice: when a write may already have reached TronSave the
    /// outcome is unknown, so agents must verify with a read tool instead of repeating the call.
    pub fn new(error: &Error, mutating: bool) -> Self {
        let Error::App(e) = error else {
            return ToolErrorPayload {
                code: "INTERNAL_ERROR".into(),
                message: "Unexpected server error.".into(),
                retryable: !mutating,
                hint: Some(
                    if mutating {
                        "Outcome unknown. Verify state with a read tool before retrying."
                    } else {
                        "Retry once; if it fails again, report the error to the user."
                    }
                    .into(),
                ),
            };
        };
        let (retryable, hint) = if mutating && e.outcome_unknown() {
            (false, Some(UNKNOWN_OUTCOME_HINT.into()))
        } else if mutating && e.code == "UPSTREAM_UNAVAILABLE" {
            // Not sent, but the failures that opened the circuit may include an earlier attempt at
            // the same write.
            let hint = "This call was not sent, but an earlier attempt may have been applied. Verify the current state with a read tool before trying again.";
            (false, Some(hint.into()))
        } else {
            let by_status = matches!(e.status, 408 | 425 | 429 | 502 | 503 | 504);
            (e.retryable.unwrap_or(by_status), e.hint.clone())
        };
        ToolErrorPayload { code: e.code.clone(), message: e.message.clone(), retryable, hint }
    }

    pub fn to_value(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message, "retryable": self.retryable });
        if let Some(hint) = self.hint.as_ref().filter(|h| !h.is_empty()) {
            error["hint"] = json!(hint);
        }
        json!({ "error": error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_write_outcomes_are_never_retryable() {
        let timeout: Error = AppError::new("t", 504, "UPSTREAM_TIMEOUT").retryable(true).into();
        assert!(ToolErrorPayload::new(&timeout, false).retryable);
        let write = ToolErrorPayload::new(&timeout, true);
        assert!(!write.retryable && write.hint.unwrap().contains("Do NOT repeat"));
    }

    #[test]
    fn internal_details_stay_out_of_tool_results() {
        let p = ToolErrorPayload::new(&Error::Internal("secret detail".into()), true);
        assert_eq!((&*p.code, p.retryable), ("INTERNAL_ERROR", false));
        assert!(!p.to_value().to_string().contains("secret"));
    }
}
