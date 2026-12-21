//! Model picker state machine: tier model picker (config flow) and model
//! select popup (chat-mode quick switch).

use async_channel::Receiver;
use crossterm::event::KeyCode;
use executor_core::spawn;
use nucleo::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo::{Config as NucleoConfig, Matcher, Utf32Str};

use super::super::state::AppMode;
use super::{App, SendAction};
use may_config::config::{ModelTier, get_model_tier};
use may_providers::models::FetchedModel;

impl App {
    /// Handle key in tier model picker.
    pub(super) fn handle_tier_model_picker_key(&mut self, code: KeyCode) -> Option<SendAction> {
        match code {
            KeyCode::Esc => {
                // Cancel and go back to config
                self.mode = AppMode::Config;
                self.tier_picker_query.clear();
            }
            KeyCode::Enter => {
                // Select model and add to tier
                if let Some(&idx) = self.tier_picker_filtered.get(self.tier_picker_selected)
                    && let Some(model) = self.tier_picker_models.get(idx)
                    && let Some(tier) = self.tier_picker_tier
                {
                    self.config
                        .models
                        .add_model(tier, &model.id, &model.provider_id);
                    self.persist_config_background();
                }
                self.mode = AppMode::Config;
                self.tier_picker_query.clear();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.tier_picker_selected = self.tier_picker_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.tier_picker_filtered.is_empty() {
                    self.tier_picker_selected =
                        (self.tier_picker_selected + 1).min(self.tier_picker_filtered.len() - 1);
                }
            }
            KeyCode::Backspace => {
                self.tier_picker_query.pop();
                self.update_tier_picker_filter();
            }
            KeyCode::Char(c) => {
                self.tier_picker_query.push(c);
                self.update_tier_picker_filter();
            }
            _ => {}
        }
        None
    }

    /// Update tier picker filtered list based on query.
    pub(super) fn update_tier_picker_filter(&mut self) {
        let query_lower = self.tier_picker_query.to_lowercase();
        self.tier_picker_filtered = self
            .tier_picker_models
            .iter()
            .enumerate()
            .filter(|(_, model)| {
                if query_lower.is_empty() {
                    return true;
                }
                let id_lower = model.id.to_lowercase();
                let provider_lower = model.provider_id.to_lowercase();
                let display_lower =
                    may_providers::models::model_display_name(&model.id).map(str::to_lowercase);
                id_lower.contains(&query_lower)
                    || provider_lower.contains(&query_lower)
                    || display_lower
                        .as_deref()
                        .is_some_and(|name| name.contains(&query_lower))
            })
            .map(|(i, _)| i)
            .collect();
        // Reset selection if out of bounds
        if self.tier_picker_selected >= self.tier_picker_filtered.len() {
            self.tier_picker_selected = 0;
        }
    }

    /// Open tier model picker for a specific tier.
    /// Returns a receiver to poll for fetched models if async fetch was started.
    pub fn open_tier_model_picker(
        &mut self,
        tier: ModelTier,
    ) -> Option<Receiver<Vec<FetchedModel>>> {
        self.tier_picker_tier = Some(tier);
        self.tier_picker_query.clear();
        self.tier_picker_selected = 0;
        self.tier_picker_models.clear();
        self.tier_picker_filtered.clear();
        self.tier_picker_loading = true;
        self.mode = AppMode::TierModelPicker;

        // Create channel and spawn fetch task
        let (tx, rx) = async_channel::bounded(1);
        let config = self.config.clone();
        spawn(async move {
            let models = may_providers::models::fetch_all_models(&config).await;
            let _ = tx.send(models).await;
        })
        .detach();

        Some(rx)
    }

    /// Kick off a live fetch of every configured provider's model catalog.
    ///
    /// Returns a receiver to poll for the result; `None` is never produced —
    /// the fetch task always sends, an empty list on total failure.
    pub fn fetch_provider_models(&self) -> Option<Receiver<Vec<FetchedModel>>> {
        let (tx, rx) = async_channel::bounded(1);
        let config = self.config.clone();
        spawn(async move {
            let models = may_providers::models::fetch_all_models(&config).await;
            let _ = tx.send(models).await;
        })
        .detach();
        Some(rx)
    }

    /// Merge live-fetched provider catalogs into the model-select list:
    /// configured tier selectors keep their lead positions, and every model
    /// a provider actually serves is appended as `provider::model`. The
    /// catalog is remembered so the next `/model` open seeds a full list.
    pub fn merge_model_select_models(&mut self, models: Vec<FetchedModel>) {
        // Families whose catalog offers 2+ effort-suffixed variants collapse
        // to the family base: the rung is chosen on the effort ladder, not
        // by picking a suffixed model entry.
        let mut families: std::collections::HashMap<(String, String), usize> =
            std::collections::HashMap::new();
        for model in &models {
            let base = may_providers::models::effort_family_base(&model.id);
            *families
                .entry((model.provider_id.clone(), base))
                .or_default() += 1;
        }
        may_providers::models::record_family_effort_rungs(&mut self.family_effort_rungs, &models);
        let family_base_of = |provider_id: &str, model_id: &str| {
            let base = may_providers::models::effort_family_base(model_id);
            families
                .get(&(provider_id.to_string(), base.clone()))
                .is_some_and(|count| *count >= 2)
                .then_some(base)
        };
        // Configured selectors pointing at a suffixed variant of a collapsed
        // family resolve to the family base too.
        for entry in &mut self.model_select_list {
            let Ok(selector) = entry.parse::<may_protocol::model_selector::ModelSelector>() else {
                continue;
            };
            if let Some(base) = family_base_of(selector.provider_id(), selector.model_id()) {
                *entry =
                    may_protocol::model_selector::ModelSelector::new(selector.provider_id(), &base)
                        .to_string();
            }
        }
        let mut seen = std::collections::HashSet::new();
        self.model_select_list
            .retain(|entry| seen.insert(entry.clone()));
        let registry = aither_models::ModelRegistry::bundled();
        let outdated_index = may_providers::models::OutdatedIndex::of(registry);
        let mut outdated_selectors = std::collections::HashSet::new();
        for model in &models {
            let id =
                family_base_of(&model.provider_id, &model.id).unwrap_or_else(|| model.id.clone());
            let selector =
                may_protocol::model_selector::ModelSelector::new(&model.provider_id, &id)
                    .to_string();
            if model.outdated {
                outdated_selectors.insert(selector.clone());
            }
            if !self.model_select_list.contains(&selector) {
                self.model_select_list.push(selector);
            }
        }
        // Keep current models ahead of outdated ones without hiding any.
        self.model_select_list.sort_by_key(|entry| {
            outdated_selectors.contains(entry)
                || entry
                    .parse::<may_protocol::model_selector::ModelSelector>()
                    .is_ok_and(|sel| outdated_index.is_outdated_id(registry, sel.model_id()))
        });
        // A failed fetch returns an empty list: keep the previous catalog
        // then, or the next open falls back to the configured-only seed.
        if !models.is_empty() {
            self.model_catalog = models;
        }
        if self.model_select_index >= self.filtered_model_select().len() {
            self.model_select_index = 0;
        }
    }

    /// The select list narrowed by `model_select_query` as
    /// `(list_index, selector)` pairs, mirroring `filtered_sessions`.
    pub fn filtered_model_select(&self) -> Vec<(usize, &String)> {
        filter_model_list(&self.model_select_list, &self.model_select_query)
    }

    /// Position of `current` in the select list, matching the renderer's
    /// `(current)` marker: an effort-suffixed selector highlights its
    /// collapsed family entry on the same provider.
    pub(super) fn model_select_position(&self, current: &str) -> Option<usize> {
        self.model_select_list
            .iter()
            .position(|entry| may_providers::models::same_selectable_model(entry, current))
    }

    /// Handle fetched models from async task.
    pub fn handle_fetched_models(&mut self, mut models: Vec<FetchedModel>) {
        // Sort by freshness and tier relevance:
        // 1. Current models before outdated ones
        // 2. Models matching the current tier (from aither_models database)
        // 3. Models in the database but not matching this tier
        // 4. Unknown models (not in database)
        let current_tier = self.tier_picker_tier;

        models.sort_by(|a, b| {
            a.outdated.cmp(&b.outdated).then_with(|| {
                let a_info = aither_models::lookup(&a.id);
                let b_info = aither_models::lookup(&b.id);

                // Check tier match
                let a_tier_match = current_tier
                    .and_then(|tier| a_info.map(|info| get_model_tier(info.id()) == tier))
                    .unwrap_or(false);
                let b_tier_match = current_tier
                    .and_then(|tier| b_info.map(|info| get_model_tier(info.id()) == tier))
                    .unwrap_or(false);

                // Priority: tier match > in database > unknown
                match (a_tier_match, b_tier_match) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => match (a_info.is_some(), b_info.is_some()) {
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        _ => {
                            a.id.cmp(&b.id)
                                .then_with(|| a.provider_id.cmp(&b.provider_id))
                        }
                    },
                }
            })
        });

        // Dedupe by (provider, model ID) so models offered by multiple
        // providers remain selectable under each provider.
        let mut seen = std::collections::HashSet::new();
        models.retain(|m| seen.insert((m.provider_id.clone(), m.id.clone())));

        self.tier_picker_models = models;
        self.update_tier_picker_filter();
        self.tier_picker_loading = false;
    }

    /// Seed the shared model-select state with the configured entries, the
    /// remembered catalog and a live catalog refresh.
    fn seed_model_select(&mut self, purpose: super::ModelSelectPurpose) {
        self.model_select_purpose = purpose;
        self.model_select_list = self.collect_all_models();
        // Seed with the catalog remembered from the last fetch so a
        // warm open paints the full list at once; the in-flight
        // refresh below re-merges whatever changed meanwhile.
        let catalog = std::mem::take(&mut self.model_catalog);
        self.merge_model_select_models(catalog);
        self.model_select_rx = self.fetch_provider_models();
        self.model_select_query.clear();
        self.model_select_index = 0;
    }

    /// The model the current picker purpose treats as its existing selection.
    #[must_use]
    pub fn model_select_current(&self) -> Option<String> {
        match &self.model_select_purpose {
            super::ModelSelectPurpose::SessionModel => self
                .current_model
                .clone()
                .or_else(|| self.config.last_model.as_ref().map(ToString::to_string)),
            super::ModelSelectPurpose::TrumanModel { .. } => self
                .session_runtime
                .truman
                .as_ref()
                .map(|truman| truman.model.to_string())
                .or_else(|| {
                    self.config
                        .experimental
                        .truman_model
                        .as_ref()
                        .map(ToString::to_string)
                }),
            super::ModelSelectPurpose::FusionSidekick => self
                .session_runtime
                .execution_mode
                .sidekick_model()
                .map(ToString::to_string)
                .or_else(|| {
                    self.config
                        .experimental
                        .fusion_sidekick_model
                        .as_ref()
                        .map(ToString::to_string)
                }),
        }
    }

    /// Highlight the purpose's existing selection, inserting it when the
    /// configured tiers and provider catalog do not carry it.
    fn highlight_model_select_current(&mut self) {
        if let Some(current) = self.model_select_current() {
            self.model_select_index = if let Some(index) = self.model_select_position(&current) {
                index
            } else {
                self.model_select_list.insert(0, current);
                0
            };
        }
    }

    /// Open the model select popup, optionally pre-narrowed by `query`.
    ///
    /// `/model` (an empty `query`) opens the picker with the highlight on
    /// the current model. `/model <query>` first resolves the query
    /// against the selector list — a hit switches at once like pressing
    /// Enter in the picker — while an ambiguous or unmatched query opens
    /// the picker with `query` already in the search line, narrowing
    /// further as the catalog fetch lands.
    pub fn open_model_select(&mut self, query: &str) -> Option<SendAction> {
        self.seed_model_select(super::ModelSelectPurpose::SessionModel);

        if let Some(selector) = resolve_model_query(&self.model_select_list, query) {
            return Some(SendAction::SwitchModel(selector));
        }

        self.model_select_query = query.to_string();
        if query.is_empty() {
            self.highlight_model_select_current();
        }
        self.mode = AppMode::ModelSelect;
        None
    }

    /// Open the effort popup for the session's main agent (`/effort`).
    pub fn open_session_effort_select(&mut self) {
        self.effort_select_purpose = super::EffortSelectPurpose::Session;
        self.effort_ladder = self.effort_ladder_for_current();
        self.effort_index = self.effort_ladder_index();
        self.mode = AppMode::EffortSelect;
        self.fetch_current_effort();
    }

    /// Open the same effort popup for the Truman simulator (`/truman effort`).
    pub fn open_truman_effort_select(&mut self) {
        let truman = self.session_runtime.truman.clone();
        let model = truman
            .as_ref()
            .map(|state| state.model.clone())
            .or_else(|| self.config.experimental.truman_model.clone());
        let Some(model) = model else {
            self.chat
                .push_notice("Choose a Truman model first with `/truman model`");
            return;
        };
        let effort = truman
            .and_then(|state| state.effort)
            .or(self.config.experimental.truman_effort)
            .unwrap_or(may_protocol::truman::DEFAULT_TRUMAN_EFFORT);
        self.effort_select_purpose = super::EffortSelectPurpose::Truman;
        self.effort_ladder = self.effort_ladder_for_selector(&model);
        self.effort_index = self
            .effort_ladder_index_for(may_protocol::model_selector::reasoning_effort_label(effort));
        self.mode = AppMode::EffortSelect;
    }

    /// Open the model select popup to choose the Truman simulator model
    /// (and optionally activate `pending_prompt` right after selection).
    pub fn open_truman_model_select(&mut self, pending_prompt: Option<String>) {
        self.seed_model_select(super::ModelSelectPurpose::TrumanModel { pending_prompt });
        self.highlight_model_select_current();
        self.mode = AppMode::ModelSelect;
    }

    /// Open the model select popup to choose Fusion mode's sidekick model,
    /// optionally pre-narrowed by `query`. A query resolving to one selector
    /// configures Fusion at once, like pressing Enter in the picker.
    pub fn open_fusion_model_select(&mut self, query: &str) -> Option<SendAction> {
        self.seed_model_select(super::ModelSelectPurpose::FusionSidekick);
        if let Some(selector) = resolve_model_query(&self.model_select_list, query) {
            return Some(SendAction::ToggleFusion(Some(selector)));
        }
        self.model_select_query = query.to_string();
        if query.is_empty() {
            self.highlight_model_select_current();
        }
        self.mode = AppMode::ModelSelect;
        None
    }

    /// Handle key in model select popup. Typing narrows the list; `j`/`k`
    /// navigate only while the query is empty, like the session picker.
    pub(super) fn handle_model_select_key(&mut self, code: KeyCode) -> Option<SendAction> {
        let filtered_len = self.filtered_model_select().len();
        match code {
            KeyCode::Esc => {
                if self.model_select_query.is_empty() {
                    self.model_select_purpose = super::ModelSelectPurpose::SessionModel;
                    self.mode = AppMode::Chat;
                } else {
                    self.model_select_query.clear();
                    self.model_select_index = 0;
                }
            }
            KeyCode::Up => {
                self.model_select_index = self.model_select_index.saturating_sub(1);
            }
            KeyCode::Down => {
                if self.model_select_index + 1 < filtered_len {
                    self.model_select_index += 1;
                }
            }
            KeyCode::Enter => {
                if let Some(&(idx, _)) = self.filtered_model_select().get(self.model_select_index)
                    && let Some(model) = self.model_select_list.get(idx).cloned()
                {
                    let purpose = std::mem::replace(
                        &mut self.model_select_purpose,
                        super::ModelSelectPurpose::SessionModel,
                    );
                    self.mode = AppMode::Chat;
                    return match purpose {
                        super::ModelSelectPurpose::SessionModel => {
                            Some(SendAction::SwitchModel(model))
                        }
                        super::ModelSelectPurpose::TrumanModel { pending_prompt } => {
                            Some(SendAction::ConfigureTrumanModel {
                                model,
                                pending_prompt,
                            })
                        }
                        super::ModelSelectPurpose::FusionSidekick => {
                            Some(SendAction::ToggleFusion(Some(model)))
                        }
                    };
                }
            }
            KeyCode::Backspace => {
                self.model_select_query.pop();
                self.model_select_index = 0;
            }
            KeyCode::Char(c) => {
                if self.model_select_query.is_empty() {
                    match c {
                        'k' => {
                            self.model_select_index = self.model_select_index.saturating_sub(1);
                            return None;
                        }
                        'j' => {
                            if self.model_select_index + 1 < filtered_len {
                                self.model_select_index += 1;
                            }
                            return None;
                        }
                        _ => {}
                    }
                }
                self.model_select_query.push(c);
                self.model_select_index = 0;
            }
            _ => {}
        }
        None
    }

    /// Handle key in the effort select panel: ←/→ moves the highlight
    /// without applying it, Enter applies it and closes, Esc closes with the
    /// effort unchanged.
    pub(super) fn handle_effort_select_key(&mut self, code: KeyCode) -> Option<SendAction> {
        match code {
            KeyCode::Left | KeyCode::Char('h') => {
                self.effort_index = self.effort_index.saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if self.effort_index + 1 < self.effort_ladder.len() {
                    self.effort_index += 1;
                }
            }
            KeyCode::Enter => {
                let purpose = std::mem::replace(
                    &mut self.effort_select_purpose,
                    super::EffortSelectPurpose::Session,
                );
                self.mode = AppMode::Chat;
                return self.selected_effort(purpose);
            }
            KeyCode::Esc => {
                self.effort_select_purpose = super::EffortSelectPurpose::Session;
                self.mode = AppMode::Chat;
            }
            _ => {}
        }
        None
    }

    /// The effort token at the highlighted rung, as the action its target expects.
    fn selected_effort(&self, purpose: super::EffortSelectPurpose) -> Option<SendAction> {
        let token = (*self.effort_ladder.get(self.effort_index)?).to_string();
        Some(match purpose {
            super::EffortSelectPurpose::Session => SendAction::SetEffort(Some(token)),
            super::EffortSelectPurpose::Truman => SendAction::SetTrumanEffort(token),
        })
    }

    /// Collect all unique models from config for model select.
    pub(super) fn collect_all_models(&self) -> Vec<String> {
        let mut models = Vec::new();
        if let Some(last) = &self.config.last_model {
            models.push(last.to_string());
        }
        for m in &self.config.models.advanced {
            let selector = m.selector().to_string();
            if !models.contains(&selector) {
                models.push(selector);
            }
        }
        for m in &self.config.models.balanced {
            let selector = m.selector().to_string();
            if !models.contains(&selector) {
                models.push(selector);
            }
        }
        for m in &self.config.models.fast {
            let selector = m.selector().to_string();
            if !models.contains(&selector) {
                models.push(selector);
            }
        }
        models
    }
}

/// Relevance group of a filtered model selector. Model ids are what the
/// picker primarily searches; provider hits stay below them except an exact
/// provider name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ModelSearchRank {
    ExactSelector,
    ExactModel,
    ExactProvider,
    ModelSubstring,
    SelectorSubstring,
}

struct ModelSearchMatch<'a> {
    index: usize,
    selector: &'a String,
    exact: bool,
    outdated: bool,
    rank: ModelSearchRank,
    score: u32,
}

/// `list` narrowed by `query` — a case-insensitive substring on the
/// `provider::model` selector, its official display name, or the rendered
/// `<name> [provider]` form — returned as `(list_index, selector)` pairs
/// ordered by relevance with current models ahead of outdated ones. An empty
/// query keeps every entry in its original order.
fn filter_model_list<'a>(list: &'a [String], query: &str) -> Vec<(usize, &'a String)> {
    if query.is_empty() {
        return list.iter().enumerate().collect();
    }
    let query = query.to_lowercase();
    let atom = Atom::new(
        &query,
        CaseMatching::Ignore,
        Normalization::Never,
        AtomKind::Substring,
        false,
    );
    let mut config = NucleoConfig::DEFAULT;
    config.prefer_prefix = true;
    let mut matcher = Matcher::new(config);
    let mut chars = Vec::new();
    let registry = aither_models::ModelRegistry::bundled();
    let outdated_index = may_providers::models::OutdatedIndex::of(registry);

    let mut ranked: Vec<ModelSearchMatch<'a>> = list
        .iter()
        .enumerate()
        .filter_map(|(index, selector)| {
            let selector_lower = selector.to_lowercase();
            let (provider, model_id) = selector_lower
                .split_once("::")
                .map_or(("", selector_lower.as_str()), |(provider, model_id)| {
                    (provider, model_id)
                });
            let display_lower =
                may_providers::models::model_display_name(model_id).map(str::to_lowercase);
            let label_lower = display_lower.as_deref().unwrap_or(model_id);
            let rendered_lower = if provider.is_empty() {
                label_lower.to_string()
            } else {
                format!("{label_lower} [{provider}]")
            };
            if !selector_lower.contains(&query)
                && !rendered_lower.contains(&query)
                && !label_lower.contains(&query)
            {
                return None;
            }
            let rank = if selector_lower == query || rendered_lower == query {
                ModelSearchRank::ExactSelector
            } else if model_id == query || label_lower == query {
                ModelSearchRank::ExactModel
            } else if !provider.is_empty() && provider == query {
                ModelSearchRank::ExactProvider
            } else if model_id.contains(&query) || label_lower.contains(&query) {
                ModelSearchRank::ModelSubstring
            } else {
                ModelSearchRank::SelectorSubstring
            };
            let haystack = if rank == ModelSearchRank::ModelSubstring {
                if model_id.contains(&query) {
                    model_id
                } else {
                    label_lower
                }
            } else if selector_lower.contains(&query) {
                &selector_lower
            } else {
                &rendered_lower
            };
            let score = {
                let haystack = Utf32Str::new(haystack, &mut chars);
                u32::from(atom.score(haystack, &mut matcher).unwrap_or(0))
            };
            let exact = matches!(
                rank,
                ModelSearchRank::ExactSelector | ModelSearchRank::ExactModel
            );
            let outdated = outdated_index.is_outdated_id(registry, model_id);
            Some(ModelSearchMatch {
                index,
                selector,
                exact,
                outdated,
                rank,
                score,
            })
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| a.outdated.cmp(&b.outdated))
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.index.cmp(&b.index))
    });
    ranked
        .into_iter()
        .map(|entry| (entry.index, entry.selector))
        .collect()
}

/// The selector a `/model <query>` resolves to without the picker: an
/// exact list entry first, then the entry that is the same selectable
/// model as `query` (its effort-family twin), else the lone substring
/// hit. `None` means the query pins down no single entry — empty,
/// ambiguous or unmatched — and belongs in the picker's search line.
fn resolve_model_query(list: &[String], query: &str) -> Option<String> {
    if query.is_empty() {
        return None;
    }
    if let Some(entry) = list.iter().find(|entry| *entry == query).or_else(|| {
        list.iter()
            .find(|entry| may_providers::models::same_selectable_model(entry, query))
    }) {
        return Some(entry.clone());
    }
    let filtered = filter_model_list(list, query);
    (filtered.len() == 1).then(|| filtered[0].1.clone())
}

#[cfg(test)]
mod tests {
    use super::{filter_model_list, resolve_model_query};

    #[test]
    fn filter_keeps_every_entry_on_an_empty_query() {
        let list = vec!["relay::o4-mini".to_string(), "google::aqa".to_string()];
        assert_eq!(filter_model_list(&list, "").len(), 2);
    }

    #[test]
    fn filter_matches_provider_or_model_case_insensitively() {
        let list = vec![
            "relay::o4-mini".to_string(),
            "google::aqa".to_string(),
            "relay::claude-opus-4-6".to_string(),
        ];
        // Pairs carry the original list index so Enter resolves the real entry.
        let by_provider = filter_model_list(&list, "GOOGLE");
        assert_eq!(by_provider.len(), 1);
        assert_eq!(by_provider[0].0, 1);
        assert_eq!(by_provider[0].1, "google::aqa");
        let by_model = filter_model_list(&list, "opus");
        assert_eq!(by_model.len(), 1);
        assert_eq!(by_model[0].0, 2);
    }

    #[test]
    fn filter_ranks_an_exact_model_before_composite_ids_containing_it() {
        let list = vec![
            "devin::fusion-claude-fable-5-2-high-sidekick-swe-2-1-medium".to_string(),
            "devin::fusion-claude-fable-5-2-low-sidekick-swe-2-1-medium".to_string(),
            "devin::swe-2-1".to_string(),
            "devin::swe-2-1-lightning".to_string(),
        ];
        let filtered = filter_model_list(&list, "swe-2-1");
        assert_eq!(filtered[0].1, "devin::swe-2-1");
    }

    #[test]
    fn filter_prefers_an_earlier_model_match_to_a_later_composite_match() {
        let list = vec![
            "devin::fusion-claude-fable-5-2-high-sidekick-swe-2-1-medium".to_string(),
            "devin::swe-2-1".to_string(),
        ];
        let filtered = filter_model_list(&list, "2-1");
        assert_eq!(filtered[0].1, "devin::swe-2-1");
    }

    #[test]
    fn query_resolves_an_exact_selector_before_its_family_twin() {
        let list = vec![
            "relay::o4-mini-high".to_string(),
            "relay::o4-mini".to_string(),
            "google::aqa".to_string(),
        ];
        assert_eq!(
            resolve_model_query(&list, "relay::o4-mini").as_deref(),
            Some("relay::o4-mini")
        );
    }

    #[test]
    fn query_resolves_an_effort_suffixed_uid_to_its_family_entry() {
        let list = vec!["relay::o4-mini".to_string(), "google::aqa".to_string()];
        assert_eq!(
            resolve_model_query(&list, "relay::o4-mini-max").as_deref(),
            Some("relay::o4-mini")
        );
    }

    #[test]
    fn query_resolves_a_lone_substring_hit() {
        let list = vec![
            "relay::o4-mini".to_string(),
            "google::aqa".to_string(),
            "anthropic::claude-sonnet-4-6".to_string(),
        ];
        assert_eq!(
            resolve_model_query(&list, "aqa").as_deref(),
            Some("google::aqa")
        );
    }

    #[test]
    fn ambiguous_unmatched_and_empty_queries_stay_in_the_picker() {
        let list = vec![
            "relay::o4-mini".to_string(),
            "google::aqa".to_string(),
            "anthropic::claude-sonnet-4-6".to_string(),
        ];
        assert_eq!(resolve_model_query(&list, "a"), None);
        assert_eq!(resolve_model_query(&list, "gpt-5"), None);
        assert_eq!(resolve_model_query(&list, ""), None);
    }

    #[test]
    fn filter_matches_display_names_and_demotes_outdated_models() {
        let registry = aither_models::ModelRegistry::bundled();
        let outdated = may_providers::models::OutdatedIndex::of(registry);
        assert!(outdated.is_outdated_id(registry, "gpt-4o"));
        assert!(!outdated.is_outdated_id(registry, "gpt-future-test"));

        let list = vec![
            "openai::gpt-4o".to_string(),
            "openai::gpt-future-test".to_string(),
            "grok::grok-4.7".to_string(),
            "devin::grok-4-7".to_string(),
        ];
        let by_family = filter_model_list(&list, "gpt");
        assert_eq!(by_family.len(), 2, "outdated models stay visible");
        assert_eq!(by_family[0].1, "openai::gpt-future-test");
        assert_eq!(by_family[1].1, "openai::gpt-4o");

        let by_display = filter_model_list(&list, "Grok 4.7");
        assert_eq!(by_display.len(), 2);
        assert_eq!(by_display[0].1, "grok::grok-4.7");
        assert_eq!(by_display[1].1, "devin::grok-4-7");
    }
}
