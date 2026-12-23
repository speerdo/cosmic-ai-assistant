//! The sentence is spoken. Instructions and switch-back commands stay on screen.
use cosmo_reason::{Failure, ReasonError, provider::preset};

/// Keep only what can safely appear in recovery instructions.
struct SwitchBack {
    provider: &'static str,
    model: Option<String>,
    custom_endpoint: bool,
}

impl SwitchBack {
    fn from_config(cfg: &cosmo_config::Config) -> Option<Self> {
        let preset = preset(&cfg.provider)?;
        let model = if cfg.model.trim().is_empty() {
            preset.default_model
        } else {
            &cfg.model
        };
        let safe = !model.is_empty()
            && !model.starts_with('-')
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
        Some(Self {
            provider: preset.name,
            model: safe.then(|| model.to_owned()),
            custom_endpoint: !cfg.api_base.is_empty() || !cfg.api_format.is_empty(),
        })
    }
}

/// Diagnostics describe the last turn. Switch-back advice also needs to
/// remember an earlier rejection if that provider is selected but never retried.
#[derive(Default)]
pub(crate) struct Recovery {
    pub last_failure: Option<String>,
    failed: std::collections::HashSet<&'static str>,
    previous: Option<SwitchBack>,
}

impl Recovery {
    pub fn leaving(&mut self, old: &cosmo_config::Config) {
        if !self.failed.contains(old.provider.as_str()) {
            self.previous = SwitchBack::from_config(old);
        }
    }

    pub fn success(&mut self, provider: &str) {
        self.failed.remove(provider);
        self.last_failure = None;
    }

    pub fn failure(&mut self, provider: &str, error: &ReasonError) -> (String, String) {
        if let Some(p) = preset(provider) {
            self.failed.insert(p.name);
        }
        // Only Http is built entirely from controlled transport diagnostics.
        // Other variants can carry configuration, keyring or model text.
        let safe_provider = preset(provider).map_or("unknown", |p| p.name);
        let cause = match error {
            ReasonError::Http(cause) => cause.as_str(),
            ReasonError::Provider(_) => "provider error",
            ReasonError::NoKey(_) => "key unavailable",
            ReasonError::BadResponse(_) => "invalid response",
            ReasonError::Config(_) => "invalid configuration",
            ReasonError::UnknownTool(_) => "unknown tool",
        };
        let kind = match error {
            ReasonError::Provider(kind) => Some(*kind),
            _ => None,
        };
        tracing::warn!(provider = safe_provider, ?kind, cause, "AI turn failed");
        let previous = self
            .previous
            .as_ref()
            .filter(|p| !self.failed.contains(p.provider));
        let (sentence, step) = explain(provider, error, previous);
        let reason = format!("{sentence} {step}");
        self.last_failure = Some(reason.clone());
        (sentence, reason)
    }
}

fn explain(provider: &str, error: &ReasonError, previous: Option<&SwitchBack>) -> (String, String) {
    let preset = preset(provider);
    // Only built-in names can become speech or shell instructions.
    let label = preset.map_or("The AI provider", |p| p.label);
    let Some(name) = preset.map(|p| p.name) else {
        return (
            "The AI provider is unknown.".into(),
            "Choose a provider in the applet under Reasoning.".into(),
        );
    };
    let kind = match error {
        ReasonError::Provider(kind) => *kind,
        ReasonError::Http(_) => Failure::Unreachable,
        ReasonError::NoKey(_) => Failure::MissingKey,
        _ => Failure::Other,
    };
    let (sentence, mut step) = match kind {
        Failure::MissingKey => (
            format!("I can't access an API key for {label}."),
            format!("Unlock the keyring or run cosmo auth-login --provider {name}"),
        ),
        Failure::RejectedKey => (
            format!("{label} rejected the API key."),
            format!("Run cosmo auth-login --provider {name}"),
        ),
        Failure::Quota => (
            format!("There's no credit or quota left on {label}."),
            "Check billing or wait for the quota to reset.".into(),
        ),
        Failure::RateLimited => (
            format!("{label} is limiting requests."),
            "Try again in a minute.".into(),
        ),
        Failure::Unreachable => (
            format!("I couldn't reach {label}."),
            if name == "local" {
                "Check that the local server is running."
            } else {
                "Check the connection and try again."
            }
            .into(),
        ),
        Failure::ModelMissing => (
            format!("{label} couldn't find the model."),
            "Pick another model in the applet.".into(),
        ),
        Failure::Other => (
            format!("The request to {label} failed."),
            "Run cosmo doctor or choose another provider.".into(),
        ),
    };
    if let Some(old) = previous {
        let provider = old.provider;
        if let Some(model) = &old.model {
            step.push_str(&format!(
                "\nSwitch back with cosmo use {provider} --model {model}"
            ));
        } else {
            step.push_str(&format!(
                "\nSelect {provider} and your previous model in the applet."
            ));
        }
        if old.custom_endpoint {
            step.push_str("\nSet the custom endpoint again in config.ron before the next request.");
        }
    } else {
        step.push_str("\nSwitch providers in the applet under Reasoning.");
    }
    (sentence, step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reselecting_a_failed_provider_is_not_a_successful_retry() {
        let mut state = Recovery::default();
        let cfg = |provider: &str| cosmo_config::Config {
            provider: provider.to_owned(),
            ..Default::default()
        };
        let error = ReasonError::Provider(Failure::RejectedKey);
        state.failure("anthropic", &error);
        state.success("ollama");
        state.leaving(&cfg("ollama"));
        state.leaving(&cfg("anthropic"));
        assert!(
            state
                .failure("openai", &error)
                .1
                .contains("cosmo use ollama")
        );
        state.success("anthropic");
        state.leaving(&cfg("anthropic"));
        assert!(
            state
                .failure("openai", &error)
                .1
                .contains("cosmo use anthropic")
        );
    }

    #[test]
    fn unknown_provider_never_offers_an_incomplete_command() {
        for failure in [Failure::MissingKey, Failure::RejectedKey] {
            let (message, step) = explain("PRIVATE", &ReasonError::Provider(failure), None);
            assert!(!message.contains("PRIVATE") && !step.contains("--provider"));
        }
    }

    #[test]
    fn recovery_omits_unsafe_models_and_endpoint_details() {
        for name in [
            "bad name",
            "one;two",
            "line\nbreak",
            "--help",
            "$(echo)",
            "ümlaut",
        ] {
            let old = SwitchBack::from_config(&cosmo_config::Config {
                provider: "openrouter".into(),
                model: name.into(),
                api_base: "https://private.invalid".into(),
                ..Default::default()
            });
            let (_, step) = explain(
                "anthropic",
                &ReasonError::NoKey("PRIVATE".into()),
                old.as_ref(),
            );
            assert!(step.contains("custom endpoint") && step.contains("previous model"));
            assert!(
                !step.contains(name)
                    && !step.contains("private.invalid")
                    && !step.contains("PRIVATE")
            );
        }
    }
}
