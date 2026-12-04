//! Per-provider and per-model reasoning-effort ladders and validation.

use aither_core::llm::model::{Ability, ReasoningEffort};
use may_protocol::model_selector::{ModelSelector, reasoning_effort_label};

use crate::config::ProviderType;

/// Trailing tokens a provider catalog uses to encode a reasoning-effort rung
/// inside the model uid (`o4-mini-high`, `claude-opus-5-5-low`).
const EFFORT_UID_TOKENS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Speed markers that may follow the effort rung in a uid
/// (`claude-opus-5-5-low-fast`, `o4-mini-high-lightning`). The marker belongs to
/// the family, the effort rung does not.
const EFFORT_UID_TAGS: &[&str] = &["-fast", "-lightning"];

/// Why a reasoning effort level is rejected for a specific model.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelEffortError {
    /// The model is known in `aither-models` to lack reasoning support.
    #[error("model '{selector}' does not support reasoning effort")]
    UnsupportedModel {
        /// The `provider::model` selector.
        selector: ModelSelector,
    },
    /// The model's provider/family does not accept `effort`.
    #[error(
        "model '{selector}' does not support reasoning effort '{}'; supported levels: {}",
        reasoning_effort_label(*effort),
        allowed.join(", ")
    )]
    UnsupportedLevel {
        /// The `provider::model` selector.
        selector: ModelSelector,
        /// The rejected effort level.
        effort: ReasoningEffort,
        /// The effort levels accepted for this model.
        allowed: &'static [&'static str],
    },
}

/// The family a catalog uid belongs to once its effort rung is stripped.
///
/// `o4-mini-high` and `o4-mini-max` share the `o4-mini` family, and a trailing
/// speed marker stays with the family (`o4-mini-high-lightning` →
/// `o4-mini-lightning`).
#[must_use]
pub fn effort_family_base(model_id: &str) -> String {
    for tag in EFFORT_UID_TAGS.iter().chain([&""]) {
        let Some(core) = model_id.strip_suffix(tag) else {
            continue;
        };
        for token in EFFORT_UID_TOKENS {
            let suffix = format!("-{token}");
            if let Some(base) = core.strip_suffix(&suffix)
                && !base.is_empty()
            {
                return format!("{base}{tag}");
            }
        }
    }
    model_id.to_string()
}

/// Position of `rung` on the canonical effort order (`none` … `max`),
/// for sorting a family's served rungs.
#[must_use]
pub fn effort_rung_rank(rung: &str) -> usize {
    EFFORT_UID_TOKENS
        .iter()
        .position(|token| *token == rung)
        .unwrap_or(usize::MAX)
}

/// The effort rung a catalog uid expresses, if it carries one
/// (`o4-mini-high-lightning` → `high`).
#[must_use]
pub fn effort_uid_token(model_id: &str) -> Option<&'static str> {
    for tag in EFFORT_UID_TAGS.iter().chain([&""]) {
        let Some(core) = model_id.strip_suffix(tag) else {
            continue;
        };
        for token in EFFORT_UID_TOKENS {
            if core
                .strip_suffix(&format!("-{token}"))
                .is_some_and(|base| !base.is_empty())
            {
                return Some(token);
            }
        }
    }
    None
}

/// The reasoning-effort ladder a provider's wire protocol expresses.
#[must_use]
pub const fn provider_effort_ladder(
    provider_type: Option<ProviderType>,
) -> &'static [&'static str] {
    const OPENAI: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    const CLAUDE: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
    const GEMINI: &[&str] = &["minimal", "low", "medium", "high"];
    match provider_type {
        Some(ProviderType::Anthropic) => CLAUDE,
        Some(ProviderType::Google) => GEMINI,
        _ => OPENAI,
    }
}

/// Whether `model_id` is known in the bundled `aither-models` registry to
/// support reasoning effort.
///
/// - `Some(true)`: known reasoning model (or catalog uid with an effort suffix).
/// - `Some(false)`: known non-reasoning model in `aither-models`.
/// - `None`: model is absent from the bundled registry (custom/new model).
#[must_use]
pub fn model_supports_reasoning_effort(model_id: &str) -> Option<bool> {
    let family = effort_family_base(model_id);
    let info = aither_models::lookup(model_id).or_else(|| aither_models::lookup(&family))?;
    if info.has_ability(Ability::Reasoning) || effort_uid_token(model_id).is_some() {
        Some(true)
    } else {
        Some(false)
    }
}

/// The reasoning-effort levels supported by `(provider_type, model_id)`.
///
/// Returns an empty slice when `model_id` is explicitly known in
/// `aither-models` not to support reasoning; otherwise returns the provider
/// protocol's effort ladder.
#[must_use]
pub fn allowed_efforts_for_model(
    provider_type: Option<ProviderType>,
    model_id: &str,
) -> &'static [&'static str] {
    if model_supports_reasoning_effort(model_id) == Some(false) {
        return &[];
    }
    provider_effort_ladder(provider_type)
}

/// Checks that `effort` is valid for `selector` under `provider_type`.
///
/// # Errors
/// Returns [`ModelEffortError`] when the model does not support reasoning
/// effort or does not accept `effort`.
pub fn validate_model_effort(
    selector: &ModelSelector,
    provider_type: Option<ProviderType>,
    effort: ReasoningEffort,
) -> Result<(), ModelEffortError> {
    let allowed = allowed_efforts_for_model(provider_type, selector.model_id());
    if allowed.is_empty() {
        return Err(ModelEffortError::UnsupportedModel {
            selector: selector.clone(),
        });
    }
    let label = reasoning_effort_label(effort);
    if !allowed.contains(&label) {
        return Err(ModelEffortError::UnsupportedLevel {
            selector: selector.clone(),
            effort,
            allowed,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ladders_enforce_model_differences() {
        let google_sel: ModelSelector = "google::gemini-2.5-pro".parse().unwrap();
        assert!(
            validate_model_effort(
                &google_sel,
                Some(ProviderType::Google),
                ReasoningEffort::Low
            )
            .is_ok()
        );
        assert!(matches!(
            validate_model_effort(
                &google_sel,
                Some(ProviderType::Google),
                ReasoningEffort::Max
            ),
            Err(ModelEffortError::UnsupportedLevel { .. })
        ));
        assert!(matches!(
            validate_model_effort(
                &google_sel,
                Some(ProviderType::Google),
                ReasoningEffort::None
            ),
            Err(ModelEffortError::UnsupportedLevel { .. })
        ));

        let anthropic_sel: ModelSelector = "anthropic::claude-sonnet-4".parse().unwrap();
        assert!(
            validate_model_effort(
                &anthropic_sel,
                Some(ProviderType::Anthropic),
                ReasoningEffort::Max
            )
            .is_ok()
        );
        assert!(matches!(
            validate_model_effort(
                &anthropic_sel,
                Some(ProviderType::Anthropic),
                ReasoningEffort::Minimal
            ),
            Err(ModelEffortError::UnsupportedLevel { .. })
        ));
    }

    #[test]
    fn non_reasoning_registry_model_rejects_effort() {
        let non_reasoning = aither_models::all_models()
            .into_iter()
            .find(|entry| {
                !entry.has_ability(Ability::Reasoning) && effort_uid_token(entry.id()).is_none()
            })
            .expect("bundled registry contains at least one non-reasoning model");
        let selector = ModelSelector::new("openai", non_reasoning.id());
        assert_eq!(
            model_supports_reasoning_effort(non_reasoning.id()),
            Some(false)
        );
        assert_eq!(
            allowed_efforts_for_model(Some(ProviderType::OpenAI), non_reasoning.id()),
            &[] as &[&str]
        );
        assert!(matches!(
            validate_model_effort(&selector, Some(ProviderType::OpenAI), ReasoningEffort::Low),
            Err(ModelEffortError::UnsupportedModel { .. })
        ));
    }

    #[test]
    fn custom_unknown_model_uses_provider_ladder() {
        let custom_sel: ModelSelector = "devin::swe-2-1-high".parse().unwrap();
        assert_eq!(model_supports_reasoning_effort("swe-2-1-high"), None);
        assert!(
            validate_model_effort(
                &custom_sel,
                Some(ProviderType::Custom),
                ReasoningEffort::Low
            )
            .is_ok()
        );
        assert!(
            validate_model_effort(
                &custom_sel,
                Some(ProviderType::Custom),
                ReasoningEffort::High
            )
            .is_ok()
        );
    }
}
