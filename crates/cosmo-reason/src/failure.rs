//! Classify at the wire boundary. A provider may echo a credential in
//! any field, including an error code. Only a fixed category escapes.
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    MissingKey,
    RejectedKey,
    Quota,
    RateLimited,
    Unreachable,
    ModelMissing,
    Other,
}

impl Failure {
    pub(crate) fn embedded(body: &Value) -> Option<Self> {
        if !body["error"].is_null() || body["type"] == "error" {
            return Some(Self::classify(200, body));
        }
        let choice = &body["choices"][0];
        if !choice["error"].is_null() || choice["finish_reason"] == "error" {
            return Some(Self::classify(200, choice));
        }
        None
    }

    pub(crate) fn classify(status: u16, body: &Value) -> Self {
        let error = body.get("error").unwrap_or(body);
        let code = &error["code"];
        let message = error["message"]
            .as_str()
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let has = |names: &[&str]| {
            [code, &error["type"]]
                .iter()
                .filter_map(|v| v.as_str())
                .any(|s| names.contains(&s))
        };
        // A 200 streaming response can carry its own numeric status.
        let status = if status == 200 {
            code.as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .unwrap_or(status)
        } else {
            status
        };
        if has(&["missing_api_key"]) {
            Self::MissingKey
        } else if status == 401 || has(&["invalid_api_key", "authentication_error", "invalid_key"])
        {
            Self::RejectedKey
        } else if status == 402
            || has(&[
                "insufficient_quota",
                "billing_error",
                "insufficient_credits",
                "billing_hard_limit_reached",
            ])
            || message.contains("credit balance is too low")
            || message.contains("insufficient credits")
        {
            Self::Quota
        } else if status == 429 || has(&["rate_limit_error", "rate_limit_exceeded"]) {
            Self::RateLimited
        } else if status == 404 || has(&["model_not_found", "not_found_error"]) {
            Self::ModelMissing
        } else if matches!(status, 408 | 502..=504 | 529) || has(&["overloaded_error"]) {
            Self::Unreachable
        } else {
            Self::Other
        }
    }
}
