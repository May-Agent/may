use std::fmt::{Display, Formatter};
use std::str::FromStr;

use aither_core::llm::model::ReasoningEffort;
use serde::de::{Error as DeError, MapAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const SELECTOR_SEPARATOR: &str = "::";
const EFFORT_SEPARATOR: char = '#';

/// Parses a case-insensitive reasoning-effort label (`none`, `minimal`, `low`,
/// `medium`, `high`, `xhigh`, `max`).
#[must_use]
pub fn parse_reasoning_effort(value: &str) -> Option<ReasoningEffort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::XHigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

/// Canonical lowercase label for a [`ReasoningEffort`] level.
#[must_use]
pub const fn reasoning_effort_label(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

/// The model id of a `provider::model` selector string, or the whole string
/// when it carries no provider prefix.
#[must_use]
pub fn selector_model_id(selector: &str) -> &str {
    selector
        .split_once(SELECTOR_SEPARATOR)
        .map_or(selector, |(_, model_id)| model_id)
}

/// A `provider::model` pair identifying a concrete model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelSelector {
    provider_id: String,
    model_id: String,
}

impl ModelSelector {
    /// Create a selector from provider and model IDs.
    ///
    /// # Panics
    ///
    /// Panics when either ID is empty or `provider_id` contains `::`.
    #[must_use]
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        let provider_id = provider_id.into();
        let model_id = model_id.into();
        assert!(
            !provider_id.trim().is_empty(),
            "model selector provider_id must not be empty"
        );
        assert!(
            !model_id.trim().is_empty(),
            "model selector model_id must not be empty"
        );
        assert!(
            !provider_id.contains(SELECTOR_SEPARATOR),
            "model selector provider_id must not contain '::'"
        );
        Self {
            provider_id,
            model_id,
        }
    }

    /// The provider part of the selector.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// The model part of the selector.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }
}

impl Display for ModelSelector {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{}{}",
            self.provider_id, SELECTOR_SEPARATOR, self.model_id
        )
    }
}

impl FromStr for ModelSelector {
    type Err = ModelSelectorParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((provider_id, model_id)) = value.split_once(SELECTOR_SEPARATOR) else {
            return Err(ModelSelectorParseError::MissingSeparator {
                value: value.to_string(),
            });
        };

        if provider_id.trim().is_empty() {
            return Err(ModelSelectorParseError::EmptyProviderId {
                value: value.to_string(),
            });
        }
        if model_id.trim().is_empty() {
            return Err(ModelSelectorParseError::EmptyModelId {
                value: value.to_string(),
            });
        }

        Ok(Self {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        })
    }
}

impl Serialize for ModelSelector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ModelSelector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ModelSelectorVisitor;

        impl Visitor<'_> for ModelSelectorVisitor {
            type Value = ModelSelector;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a model selector string in the form <provider_id>::<model_id>")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: DeError,
            {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(ModelSelectorVisitor)
    }
}

/// Error type for parsing a `provider::model` selector.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ModelSelectorParseError {
    /// The selector is missing the `::` separator.
    #[error("invalid model selector '{value}': expected '<provider_id>::<model_id>'")]
    MissingSeparator {
        /// Raw selector text that failed to parse.
        value: String,
    },
    /// The selector's provider id is empty.
    #[error("invalid model selector '{value}': provider id must not be empty")]
    EmptyProviderId {
        /// Raw selector text that failed to parse.
        value: String,
    },
    /// The selector's model id is empty.
    #[error("invalid model selector '{value}': model id must not be empty")]
    EmptyModelId {
        /// Raw selector text that failed to parse.
        value: String,
    },
}

/// Error type for parsing a [`TierModel`] (`provider::model` or
/// `provider::model#<effort>`).
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum TierModelParseError {
    /// The `provider::model` selector part is invalid.
    #[error(transparent)]
    Selector(#[from] ModelSelectorParseError),
    /// The `#<effort>` suffix does not name a known effort level.
    #[error(
        "invalid reasoning effort '{effort}' in '{value}': expected one of none, minimal, low, medium, high, xhigh, max"
    )]
    InvalidEffort {
        /// Raw entry text that failed to parse.
        value: String,
        /// The unrecognized effort token.
        effort: String,
    },
}

/// A model tier entry: a `provider::model` selector paired with an optional
/// reasoning effort level.
///
/// In TOML and JSON, deserializes from a plain `"provider::model"` string,
/// `"provider::model#<effort>"`, or a table/object
/// `{ model = "provider::model", effort = "<level>" }`. Serializes as a plain
/// string when `effort` is absent and as `{ model, effort }` when set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierModel {
    /// The concrete `provider::model` selector.
    pub model: ModelSelector,
    /// Optional reasoning effort pinned for this tier entry.
    pub effort: Option<ReasoningEffort>,
}

impl TierModel {
    /// Creates a tier entry from `model` and optional `effort`.
    #[must_use]
    pub const fn new(model: ModelSelector, effort: Option<ReasoningEffort>) -> Self {
        Self { model, effort }
    }

    /// Creates a tier entry with no pinned effort.
    #[must_use]
    pub const fn from_selector(model: ModelSelector) -> Self {
        Self {
            model,
            effort: None,
        }
    }

    /// The concrete `provider::model` selector.
    #[must_use]
    pub const fn selector(&self) -> &ModelSelector {
        &self.model
    }

    /// The provider part of the selector.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        self.model.provider_id()
    }

    /// The model part of the selector.
    #[must_use]
    pub fn model_id(&self) -> &str {
        self.model.model_id()
    }

    /// The configured effort, if any.
    #[must_use]
    pub const fn effort(&self) -> Option<ReasoningEffort> {
        self.effort
    }
}

impl From<ModelSelector> for TierModel {
    fn from(model: ModelSelector) -> Self {
        Self::from_selector(model)
    }
}

impl AsRef<ModelSelector> for TierModel {
    fn as_ref(&self) -> &ModelSelector {
        &self.model
    }
}

impl Display for TierModel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.effort {
            Some(effort) => write!(
                f,
                "{}{}{}",
                self.model,
                EFFORT_SEPARATOR,
                reasoning_effort_label(effort)
            ),
            None => Display::fmt(&self.model, f),
        }
    }
}

impl FromStr for TierModel {
    type Err = TierModelParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (selector_str, effort) = match value.rsplit_once(EFFORT_SEPARATOR) {
            Some((left, right)) => {
                let parsed = parse_reasoning_effort(right).ok_or_else(|| {
                    TierModelParseError::InvalidEffort {
                        value: value.to_string(),
                        effort: right.to_string(),
                    }
                })?;
                (left, Some(parsed))
            }
            None => (value, None),
        };
        let model = selector_str.parse::<ModelSelector>()?;
        Ok(Self { model, effort })
    }
}

impl Serialize for TierModel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self.effort {
            None => serializer.serialize_str(&self.model.to_string()),
            Some(effort) => {
                let mut state = serializer.serialize_struct("TierModel", 2)?;
                state.serialize_field("model", &self.model)?;
                state.serialize_field("effort", &effort)?;
                state.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for TierModel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TierModelVisitor;

        impl<'de> Visitor<'de> for TierModelVisitor {
            type Value = TierModel;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(
                    "a model selector string ('<provider>::<model>' or '<provider>::<model>#<effort>') or a table { model = '<provider>::<model>', effort = '<level>' }",
                )
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: DeError,
            {
                value.parse().map_err(E::custom)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut model: Option<ModelSelector> = None;
                let mut effort: Option<ReasoningEffort> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "model" => {
                            if model.is_some() {
                                return Err(DeError::duplicate_field("model"));
                            }
                            model = Some(map.next_value()?);
                        }
                        "effort" => {
                            if effort.is_some() {
                                return Err(DeError::duplicate_field("effort"));
                            }
                            effort = map.next_value()?;
                        }
                        other => {
                            return Err(DeError::unknown_field(other, &["model", "effort"]));
                        }
                    }
                }
                let model = model.ok_or_else(|| DeError::missing_field("model"))?;
                Ok(TierModel { model, effort })
            }
        }

        deserializer.deserialize_any(TierModelVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ModelSelector, ModelSelectorParseError, ReasoningEffort, TierModel, TierModelParseError,
        parse_reasoning_effort, reasoning_effort_label,
    };

    #[test]
    fn parses_selector() {
        let selector: ModelSelector = "openai::gpt-5".parse().unwrap();
        assert_eq!(selector.provider_id(), "openai");
        assert_eq!(selector.model_id(), "gpt-5");
        assert_eq!(selector.to_string(), "openai::gpt-5");
    }

    #[test]
    fn rejects_legacy_bare_model_ids() {
        let error = "gpt-5".parse::<ModelSelector>().unwrap_err();
        assert_eq!(
            error,
            ModelSelectorParseError::MissingSeparator {
                value: "gpt-5".to_string()
            }
        );
    }

    #[test]
    fn tier_model_roundtrips_plain_and_effort_forms() {
        let plain: TierModel = "openai::gpt-5".parse().unwrap();
        assert_eq!(plain.provider_id(), "openai");
        assert_eq!(plain.model_id(), "gpt-5");
        assert_eq!(plain.effort(), None);
        assert_eq!(plain.to_string(), "openai::gpt-5");
        assert_eq!(serde_json::to_string(&plain).unwrap(), "\"openai::gpt-5\"");

        let with_effort: TierModel = "openai::gpt-5#low".parse().unwrap();
        assert_eq!(with_effort.effort(), Some(ReasoningEffort::Low));
        assert_eq!(with_effort.to_string(), "openai::gpt-5#low");
        let json = serde_json::to_value(&with_effort).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"model": "openai::gpt-5", "effort": "low"})
        );
        let from_obj: TierModel = serde_json::from_value(json).unwrap();
        assert_eq!(from_obj, with_effort);

        let err = "openai::gpt-5#turbo".parse::<TierModel>().unwrap_err();
        assert!(matches!(err, TierModelParseError::InvalidEffort { .. }));
    }

    #[test]
    fn effort_label_and_parse_roundtrip() {
        for effort in [
            ReasoningEffort::None,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            let label = reasoning_effort_label(effort);
            assert_eq!(parse_reasoning_effort(label), Some(effort));
            assert_eq!(
                parse_reasoning_effort(&label.to_ascii_uppercase()),
                Some(effort)
            );
        }
        assert_eq!(parse_reasoning_effort("invalid"), None);
    }
}
