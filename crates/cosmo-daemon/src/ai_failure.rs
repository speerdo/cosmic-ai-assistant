//! The sentence is spoken. Instructions and switch-back commands stay on screen.
use cosmo_reason::{Failure, ReasonError, provider::preset};

pub(crate) fn explain(
    provider: &str,
    error: &ReasonError,
    previous: Option<&str>,
) -> (String, String) {
    let preset = preset(provider);
    // Only built-in names can become speech or shell instructions.
    let label = preset.map_or("The AI provider", |p| p.label);
    let name = preset.map_or("", |p| p.name);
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
    if let Some(old) = previous
        .and_then(cosmo_reason::provider::preset)
        .filter(|p| p.name != name)
    {
        step.push_str(&format!("\nSwitch back with cosmo use {}", old.name));
    } else {
        step.push_str("\nSwitch providers in the applet under Reasoning.");
    }
    (sentence, step)
}
