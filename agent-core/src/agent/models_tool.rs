//! The `models` command: what each model tier resolves to, and the
//! `provider::model` selectors a `subagent` call may name.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use aither_core::llm::{Tool, ToolResult};
use askama::Template;
use may_config::config::ProviderType;
use may_protocol::model_selector::{TierModel, reasoning_effort_label};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::subagent::Tier;

/// What `models` lists: the session's model and the tier entries each tier
/// resolves, captured when the session's commands are built — a config
/// change rebuilds them with a fresh listing.
#[derive(Debug, Clone)]
pub struct ModelListing {
    /// The session's own model, as `provider::model`.
    pub session: crate::ModelSelector,
    /// `(tier, entries)` in priority order; an empty list resolves to
    /// `session`.
    pub tiers: Vec<(Tier, Vec<TierModel>)>,
    /// Resolved provider types by provider id, for per-model effort ladders.
    pub provider_types: BTreeMap<String, ProviderType>,
}

/// List the models a `subagent` call may name and what each tier resolves to.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ModelsArgs {
    /// Also list the models a newer generation of their line replaced,
    /// hidden by default; `--model` keeps accepting them either way.
    #[serde(default)]
    pub full: bool,
}

/// The `models` command.
#[derive(Debug)]
pub struct ModelsTool {
    listing: ModelListing,
}

impl ModelsTool {
    /// Lists `listing`.
    #[must_use]
    pub const fn new(listing: ModelListing) -> Self {
        Self { listing }
    }
}

/// A tier's resolution row.
struct TierRow {
    /// `advanced`, `balanced` or `fast`.
    label: &'static str,
    /// The `provider::model` it resolves to.
    resolved: String,
    /// Configured effort label, or empty when unset.
    effort: String,
    /// The resolution is the session model rather than a configured selector.
    session: bool,
    /// The resolved model is retired or superseded.
    outdated: bool,
}

/// One in-play selector.
struct ModelLine {
    /// The `provider::model` a call may name.
    selector: String,
    /// What it is in play as, when it is not a bare extra.
    note: String,
    /// Comma-separated supported effort levels for `--model` + `--effort`, or
    /// empty when the model does not support reasoning effort.
    efforts: String,
    /// It is retired or superseded.
    outdated: bool,
}

#[derive(Template)]
#[template(path = "models.txt", escape = "none")]
struct ModelsText {
    /// The three tier rows.
    tiers: Vec<TierRow>,
    /// The in-play selectors this call shows.
    lines: Vec<ModelLine>,
    /// In-play selectors hidden as outdated; 0 under `--full`.
    hidden: usize,
}

#[allow(clippy::unused_async_trait_impl, reason = "the trait method is async")]
impl Tool for ModelsTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("models")
    }

    type Arguments = ModelsArgs;
    type Res = ToolResult;
    type Error = core::convert::Infallible;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: aither_core::llm::ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        let registry = aither_models::ModelRegistry::bundled();
        let index = crate::models::OutdatedIndex::of(registry);
        let outdated =
            |selector: &crate::ModelSelector| index.is_outdated_id(registry, selector.model_id());
        // What a tier resolves to is shown either way — hiding it would
        // misreport what runs; other outdated selectors are hidden unless
        // `--full` asks for everything.
        let mut resolved = HashSet::from([self.listing.session.to_string()]);
        let mut tiers = Vec::new();
        for (tier, entries) in &self.listing.tiers {
            let (model, effort, session) = entries.first().map_or_else(
                || (self.listing.session.clone(), String::new(), true),
                |entry| {
                    (
                        entry.model.clone(),
                        entry
                            .effort
                            .map_or_default(reasoning_effort_label)
                            .to_string(),
                        false,
                    )
                },
            );
            resolved.insert(model.to_string());
            tiers.push(TierRow {
                label: tier.label(),
                resolved: model.to_string(),
                effort,
                session,
                outdated: outdated(&model),
            });
        }
        let mut lines = Vec::new();
        let mut seen = HashSet::new();
        let mut hidden = 0;
        let provider_types = &self.listing.provider_types;
        let mut push = |selector: &crate::ModelSelector, note: String| {
            let name = selector.to_string();
            if !seen.insert(name.clone()) {
                return;
            }
            let is_outdated = outdated(selector);
            if is_outdated && !resolved.contains(&name) && !args.full {
                hidden += 1;
                return;
            }
            let ptype = provider_types
                .get(selector.provider_id())
                .copied()
                .or_else(|| Some(ProviderType::from_id(selector.provider_id())));
            let efforts = may_config::effort::allowed_efforts_for_model(ptype, selector.model_id())
                .join(", ");
            lines.push(ModelLine {
                selector: name,
                note,
                efforts,
                outdated: is_outdated,
            });
        };
        push(&self.listing.session, "the session model".to_string());
        for (tier, entries) in &self.listing.tiers {
            for entry in entries {
                push(entry.selector(), tier.label().to_string());
            }
        }
        let text = ModelsText {
            tiers,
            lines,
            hidden,
        }
        .render()
        .expect("the models template renders");
        Ok(ToolResult::text(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModelSelector;
    use aither_core::llm::model::ReasoningEffort;
    use aither_core::llm::tool::ToolContext;

    #[tokio::test]
    async fn models_output_lists_tier_efforts_and_per_model_effort_ladders() {
        let listing = ModelListing {
            session: ModelSelector::new("anthropic", "claude-sonnet-4"),
            tiers: vec![
                (
                    Tier::Advanced,
                    vec![TierModel::new(
                        ModelSelector::new("anthropic", "claude-opus-4"),
                        Some(ReasoningEffort::Max),
                    )],
                ),
                (
                    Tier::Balanced,
                    vec![TierModel::new(
                        ModelSelector::new("google", "gemini-2.5-pro"),
                        Some(ReasoningEffort::Medium),
                    )],
                ),
                (
                    Tier::Fast,
                    vec![TierModel::new(
                        ModelSelector::new("google", "gemini-2.5-flash"),
                        Some(ReasoningEffort::Low),
                    )],
                ),
            ],
            provider_types: BTreeMap::from([
                ("anthropic".to_string(), ProviderType::Anthropic),
                ("google".to_string(), ProviderType::Google),
            ]),
        };
        let tool = ModelsTool::new(listing);
        let result = tool
            .call(ModelsArgs { full: true }, ToolContext::default())
            .await
            .expect("models call");
        let text = result.as_text().expect("text output");
        assert!(
            text.contains("advanced → anthropic::claude-opus-4 (effort: max)"),
            "{text}"
        );
        assert!(
            text.contains("fast → google::gemini-2.5-flash (effort: low)"),
            "{text}"
        );
        assert!(
            text.contains(
                "anthropic::claude-opus-4 — advanced [efforts: none, low, medium, high, xhigh, max]"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "google::gemini-2.5-pro — balanced [efforts: minimal, low, medium, high]"
            ),
            "{text}"
        );
    }
}
