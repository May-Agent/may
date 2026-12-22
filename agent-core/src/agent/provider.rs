//! Provider selection and LLM client construction for `MayAgent`.
//!
//! Resolves an explicit `<provider_id>::<model_id>` selector into one
//! concrete provider instance, then builds the `CloudProvider` client
//! with the right base URL, API key, and per-provider quirks
//! (`OpenRouter`, `DeepSeek`, Ollama, `LMStudio`, Copilot, custom
//! OpenAI-compatible proxies, etc.). Also exposes [`ModelSlot`], a model
//! paired with the [`Parameters`] aither sends its requests with.

use std::collections::HashSet;

use aither_cloud::{
    CloudProvider, claude::Claude, codex::Codex, copilot::Copilot, gemini::Gemini, openai::OpenAI,
};
use aither_core::LanguageModel;
use std::pin::Pin;

use aither_core::llm::{
    Classify, Event as LlmEvent, Failure, GenerateError, LLMRequest, RetryPolicy, TokenCounting,
    model::{Ability, Parameters, Profile as ModelProfile, ReasoningEffort},
};
use futures_lite::{Stream, StreamExt as _};

use super::may::MayAgentError;
use super::session_model::{PushedModel, SessionModel};
use crate::cloud::access::{PushedProviders, ResolvedProvider};
use crate::config::{
    MayConfig, ModelTier, NativeToolsConfig, ProviderApi, ProviderInstance, ProviderType,
};
use crate::copilot::clear_copilot_credentials;
use crate::model_selector::{ModelSelector, TierModel};
use crate::secrets::SecretRedactor;

const ERR_NO_MODELS: &str = include_str!("../texts/agent_err_no_models.txt");

pub(super) fn err_no_provider(model: &str) -> String {
    format!("No provider available for model '{model}'. Use /config to add providers.")
}

pub(super) fn err_api_key_required(provider: &str) -> String {
    format!("API key required for provider '{provider}'")
}

/// Parses a session `provider::model` selector string.
pub(super) fn parse_model_selector(selector: &str) -> Result<ModelSelector, MayAgentError> {
    selector.parse::<ModelSelector>().map_err(|error| {
        MayAgentError::MissingApiKey(format!("Invalid model selector '{selector}': {error}"))
    })
}

/// The providers models resolve against.
///
/// The configured ones, with those a fronting daemon pushed to this cloud
/// home laid over them. The pushed ones never enter the configuration, so
/// nothing that saves it can carry them.
#[derive(Debug, Clone, Copy)]
pub struct Providers<'a> {
    config: &'a MayConfig,
    pushed: &'a PushedProviders,
}

impl<'a> Providers<'a> {
    /// `config`'s providers, with `pushed` over them.
    #[must_use]
    pub const fn new(config: &'a MayConfig, pushed: &'a PushedProviders) -> Self {
        Self { config, pushed }
    }

    /// The configuration the model selectors come from.
    #[must_use]
    pub const fn config(&self) -> &'a MayConfig {
        self.config
    }

    /// The tier entries (model + optional effort) of `tier`, in priority order:
    /// the configured ones, or, when the configuration has none, those a
    /// fronting daemon pushed.
    #[must_use]
    pub fn tier_entries(&self, tier: ModelTier) -> Vec<TierModel> {
        let configured = self.config.models.tier_entries(tier);
        if configured.is_empty() {
            self.pushed.tiers().entries(tier).to_vec()
        } else {
            configured.to_vec()
        }
    }

    /// The models of `tier`, in priority order: the configured ones, or,
    /// when the configuration has none, those a fronting daemon pushed.
    #[must_use]
    pub fn tier(&self, tier: ModelTier) -> Vec<ModelSelector> {
        if tier == ModelTier::ImageGeneration {
            return self.config.models.image_generation.clone();
        }
        self.tier_entries(tier)
            .into_iter()
            .map(|entry| entry.model)
            .collect()
    }

    /// Provider `id`: the pushed one when there is one, else the configured.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<ResolvedProvider> {
        self.pushed.get(id).or_else(|| {
            self.config
                .get_provider(id)
                .map(|instance| ResolvedProvider {
                    instance: instance.clone(),
                    access: None,
                })
        })
    }

    /// Every provider, in id order.
    fn all(&self) -> Vec<(String, ResolvedProvider)> {
        let mut all = self.pushed.all();
        all.extend(
            self.config
                .provider
                .iter()
                .filter(|(id, _)| self.pushed.get(id).is_none())
                .map(|(id, instance)| {
                    (
                        id.clone(),
                        ResolvedProvider {
                            instance: instance.clone(),
                            access: None,
                        },
                    )
                }),
        );
        all.sort_by(|left, right| left.0.cmp(&right.0));
        all
    }
}

fn resolve_model_selector(
    providers: Providers<'_>,
    selector: &ModelSelector,
) -> Result<ResolvedProvider, MayAgentError> {
    let provider_id = selector.provider_id();
    let Some(provider) = providers.get(provider_id) else {
        return Err(MayAgentError::MissingApiKey(err_no_provider(
            selector.model_id(),
        )));
    };
    if !provider.instance.is_valid(provider_id) {
        return Err(MayAgentError::MissingApiKey(err_no_provider(
            selector.model_id(),
        )));
    }
    if !provider
        .instance
        .can_serve_model(provider_id, selector.model_id())
    {
        return Err(MayAgentError::Llm(format!(
            "Provider '{provider_id}' cannot serve configured model '{}'",
            selector.model_id()
        )));
    }

    Ok(provider)
}

/// Maximum silence allowed between consecutive events on a model response
/// stream before aborting so a hanging upstream cannot wedge a session.
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Extended stream idle timeout for high-effort reasoning models (`High`,
/// `XHigh`, `Max`), which can legitimately spend up to 10 minutes in prefill
/// or deep reasoning before emitting their next stream event.
const HIGH_REASONING_STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Returns the stream idle timeout for a request's configured reasoning effort.
const fn stream_idle_timeout(effort: Option<ReasoningEffort>) -> std::time::Duration {
    match effort {
        Some(ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max) => {
            HIGH_REASONING_STREAM_IDLE_TIMEOUT
        }
        _ => STREAM_IDLE_TIMEOUT,
    }
}

/// Longest a provider's non-stream wait — building a client (auth refresh,
/// discovery) or answering a profile or token-count call — may run before
/// it is failed: none of it is bounded downstream like the response stream.
const PROVIDER_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Why a [`RedactedModel`] request failed.
#[derive(Debug, thiserror::Error)]
pub enum RedactedError<E> {
    /// The stored secrets could not be read; the request was not sent.
    #[error(transparent)]
    Secrets(crate::secrets::SecretError),
    /// The inner model failed.
    #[error(transparent)]
    Model(E),
    /// The model response stream produced no event within the idle timeout.
    #[error("model stream timed out after {}s without a response", .0.as_secs())]
    StreamTimeout(std::time::Duration),
}

impl<E: Classify> Classify for RedactedError<E> {
    fn failure(&self) -> Failure {
        match self {
            Self::Secrets(_) => Failure::permanent(),
            Self::Model(error) => error.failure(),
            Self::StreamTimeout(_) => Failure::transient(),
        }
    }
}

impl<E> RedactedError<E> {
    /// Wraps the inner failure of a structured generation or token count.
    fn of_generate(error: GenerateError<E>) -> GenerateError<Self> {
        match error {
            GenerateError::Provider(error) => GenerateError::Provider(Self::Model(error)),
            GenerateError::Parse { source, response } => GenerateError::Parse { source, response },
        }
    }
}

/// A [`LanguageModel`] that replaces every stored secret value in a request
/// with the secret's name before the request reaches the inner model.
///
/// A request is never sent when the stored secrets cannot be read: it fails
/// with [`RedactedError::Secrets`] instead.
///
/// The secrets are read when each request is sent, so one added mid-session
/// applies from its next request. `respond`, `generate`, and the endpoint
/// token count all redact the request before forwarding to the inner model so
/// provider-specific structured-output overrides keep working without
/// bypassing redaction.
#[derive(Debug, Clone)]
pub struct RedactedModel<M> {
    inner: M,
    redactor: SecretRedactor,
    /// Replaces the context length of the inner model's profile.
    context_window: Option<u32>,
}

impl<M> RedactedModel<M> {
    /// Wraps `inner`, redacting the secrets `redactor` reads.
    pub const fn new(inner: M, redactor: SecretRedactor) -> Self {
        Self {
            inner,
            redactor,
            context_window: None,
        }
    }

    /// Reports `window`, when known, as the model's context length instead
    /// of the inner model's own.
    #[must_use]
    pub const fn with_context_window(mut self, window: Option<u32>) -> Self {
        self.context_window = window;
        self
    }
}

/// Fails `fut` with `on_timeout` when it has not finished within `timeout`.
///
/// The bound covers the whole future, not each poll.
///
/// # Errors
/// `on_timeout`'s error when `fut` runs past `timeout`, else `fut`'s.
pub async fn bounded<T, E>(
    timeout: std::time::Duration,
    fut: impl Future<Output = Result<T, E>>,
    on_timeout: impl FnOnce(std::time::Duration) -> E,
) -> Result<T, E> {
    enum Out<T, E> {
        Value(Result<T, E>),
        Timeout,
    }
    match futures_lite::future::race(async { Out::Value(fut.await) }, async {
        async_io::Timer::after(timeout).await;
        Out::Timeout
    })
    .await
    {
        Out::Value(result) => result,
        Out::Timeout => Err(on_timeout(timeout)),
    }
}

/// Aborts `stream` with [`RedactedError::StreamTimeout`] if no item arrives
/// within `timeout`.
fn with_stream_idle_timeout<S, E>(
    stream: Pin<Box<S>>,
    timeout: std::time::Duration,
) -> impl Stream<Item = Result<LlmEvent, RedactedError<E>>> + Send
where
    S: Stream<Item = Result<LlmEvent, RedactedError<E>>> + Send + ?Sized,
    E: Send,
{
    futures_lite::stream::unfold(Some(stream), move |state| async move {
        let mut stream = state?;
        let next = futures_lite::future::race(async { stream.next().await.map(Ok) }, async {
            async_io::Timer::after(timeout).await;
            Some(Err(RedactedError::StreamTimeout(timeout)))
        })
        .await?;
        match next {
            Ok(item) => Some((item, Some(stream))),
            Err(timeout_err) => Some((Err(timeout_err), None)),
        }
    })
}

/// Opens a response stream via `open`, automatically retrying per `policy` when
/// no first event arrives within `idle_timeout` (prefill / initial-reasoning
/// stall). Once the first event arrives, subsequent gaps are guarded by
/// `with_stream_idle_timeout` (which `aither-agent` retries as a mid-stream
/// transient break).
async fn open_stream_with_idle_retry<'a, S, E, F>(
    mut open: F,
    idle_timeout: std::time::Duration,
    policy: RetryPolicy,
) -> Pin<Box<dyn Stream<Item = Result<LlmEvent, RedactedError<E>>> + Send + 'a>>
where
    S: Stream<Item = Result<LlmEvent, RedactedError<E>>> + Send + 'a + ?Sized,
    E: Send + 'a,
    F: FnMut() -> Pin<Box<S>>,
{
    enum First<T, E> {
        Item(Option<Result<T, RedactedError<E>>>),
        Timeout,
    }

    let transient = Failure::transient();
    let mut retries = 0u32;
    loop {
        let mut inner = open();
        let first = futures_lite::future::race(async { First::Item(inner.next().await) }, async {
            async_io::Timer::after(idle_timeout).await;
            First::Timeout
        })
        .await;
        match first {
            First::Item(Some(item)) => {
                let rest = with_stream_idle_timeout(inner, idle_timeout);
                return Box::pin(futures_lite::stream::once(item).chain(rest));
            }
            First::Item(None) => return Box::pin(futures_lite::stream::empty()),
            First::Timeout => {
                if !policy.allows(retries, &transient) {
                    return Box::pin(futures_lite::stream::once(Err(
                        RedactedError::StreamTimeout(idle_timeout),
                    )));
                }
                let delay = policy.delay(retries, &transient);
                tracing::warn!(
                    attempt = retries + 1,
                    timeout_secs = idle_timeout.as_secs(),
                    delay_ms = delay.as_millis(),
                    "model stream timed out before first event; retrying"
                );
                retries += 1;
                async_io::Timer::after(delay).await;
            }
        }
    }
}

impl<M> LanguageModel for RedactedModel<M>
where
    M: LanguageModel,
{
    type Error = RedactedError<M::Error>;

    fn respond(
        &self,
        mut request: LLMRequest,
    ) -> impl Stream<Item = Result<LlmEvent, Self::Error>> + Send {
        // Boxed here: `flatten` would otherwise embed the provider's
        // multi-KB response state machine by value in every future that
        // awaits this stream.
        Box::pin(
            futures_lite::stream::once_future(async move {
                let events: Pin<Box<dyn Stream<Item = Result<LlmEvent, Self::Error>> + Send + '_>> =
                    match self.redactor.current().await {
                        Ok(redactions) => {
                            redactions.redact_request(&mut request);
                            let idle_timeout =
                                stream_idle_timeout(request.parameters().reasoning_effort);
                            let policy = self.inner.retry_policy();
                            open_stream_with_idle_retry(
                                move || {
                                    Box::pin(
                                        self.inner
                                            .respond(request.clone())
                                            .map(|event| event.map_err(RedactedError::Model)),
                                    )
                                },
                                idle_timeout,
                                policy,
                            )
                            .await
                        }
                        Err(error) => Box::pin(futures_lite::stream::once(Err(
                            RedactedError::Secrets(error),
                        ))),
                    };
                events
            })
            .flatten(),
        )
    }

    #[allow(
        clippy::manual_async_fn,
        reason = "boxing the future keeps callers below clippy::large_futures"
    )]
    fn generate<T: schemars::JsonSchema + serde::de::DeserializeOwned + 'static>(
        &self,
        mut request: LLMRequest,
    ) -> impl Future<Output = Result<T, GenerateError<Self::Error>>> + Send {
        Box::pin(async move {
            let redactions = self
                .redactor
                .current()
                .await
                .map_err(|error| GenerateError::Provider(RedactedError::Secrets(error)))?;
            redactions.redact_request(&mut request);
            self.inner
                .generate(request)
                .await
                .map_err(RedactedError::of_generate)
        })
    }

    fn retry_policy(&self) -> RetryPolicy {
        self.inner.retry_policy()
    }

    async fn profile(&self) -> Result<ModelProfile, Self::Error> {
        let mut profile = bounded(
            PROVIDER_SETUP_TIMEOUT,
            Box::pin(async { self.inner.profile().await.map_err(RedactedError::Model) }),
            RedactedError::StreamTimeout,
        )
        .await?;
        if let Some(window) = self.context_window {
            profile.context_length = window;
        }
        Ok(profile)
    }

    fn token_counting(&self) -> TokenCounting {
        self.inner.token_counting()
    }

    /// Counts the redacted request: an endpoint count sends it to the
    /// provider.
    fn count_tokens(
        &self,
        request: &LLMRequest,
    ) -> impl Future<Output = Result<Option<u32>, GenerateError<Self::Error>>> + Send {
        let mut request = request.clone();
        async move {
            let redactions = self
                .redactor
                .current()
                .await
                .map_err(|error| GenerateError::Provider(RedactedError::Secrets(error)))?;
            redactions.redact_request(&mut request);
            bounded(
                PROVIDER_SETUP_TIMEOUT,
                Box::pin(async {
                    self.inner
                        .count_tokens(&request)
                        .await
                        .map_err(RedactedError::of_generate)
                }),
                |timeout| GenerateError::Provider(RedactedError::StreamTimeout(timeout)),
            )
            .await
        }
    }

    /// Counts model output, which holds no secret to redact.
    fn count_text(&self, text: &str) -> Option<u32> {
        self.inner.count_text(text)
    }
}

/// The model every provider client is built as: a [`SessionModel`] behind
/// secret redaction. [`build_cloud_provider_from_instance`] is the only
/// constructor, so no request leaves May without passing it.
pub type ProviderLlm = RedactedModel<SessionModel>;

pub use may_protocol::model_slot::ModelSlot;

/// [`request_parameters_for`] for a session's `selector`, looking the provider
/// instance up in `config`.
pub(super) fn session_request_parameters(
    providers: Providers<'_>,
    selector: &ModelSelector,
    reasoning_effort: Option<ReasoningEffort>,
) -> Parameters {
    let provider_id = selector.provider_id();
    let provider = providers.get(provider_id);
    let provider_type = provider
        .as_ref()
        .map(|provider| provider.instance.resolve_type(provider_id));
    let mut parameters = request_parameters_for(
        provider_id,
        provider.as_ref().map(|provider| &provider.instance),
        selector.model_id(),
        reasoning_effort,
    );
    if reasoning_text_requested(provider_type, selector.model_id(), reasoning_effort) {
        parameters = parameters.include_reasoning(true);
    }
    parameters
}

/// Whether a session's requests should ask the provider to stream its
/// reasoning text, so the UI can show the thinking block.
///
/// An explicit effort asks for it on every provider. A model that reasons by
/// default gets it too — except on Anthropic, where asking alone would turn
/// adaptive thinking on for models whose default is off.
#[must_use]
pub fn reasoning_text_requested(
    provider_type: Option<ProviderType>,
    model_id: &str,
    effort: Option<ReasoningEffort>,
) -> bool {
    if matches!(effort, Some(ReasoningEffort::None)) {
        return false;
    }
    if effort.is_some() {
        return true;
    }
    provider_type.is_some_and(|t| t != ProviderType::Anthropic)
        && aither_models::lookup(model_id).is_some_and(|info| info.has_ability(Ability::Reasoning))
}

/// Computes the [`Parameters`] a model should run with: `reasoning_effort`
/// plus the provider-hosted web tools `instance`'s `native_tools` enables
/// for the provider type `provider_id` resolves to, gated by the model's own
/// abilities.
///
/// The prompt cache is aither's: it sets the key and breakpoints itself.
///
/// `instance` is `None` when `provider_id` is absent from the config.
pub(super) fn request_parameters_for(
    provider_id: &str,
    instance: Option<&ProviderInstance>,
    model_id: &str,
    reasoning_effort: Option<ReasoningEffort>,
) -> Parameters {
    let mut request_parameters = Parameters::default();
    if let Some(reasoning_effort) = reasoning_effort {
        request_parameters = request_parameters.reasoning_effort(reasoning_effort);
    }

    // Enable provider-hosted web tools only for the resolved provider type:
    // each provider crate reads its own `native_tools` section, and the
    // portable `websearch` flag reaches OpenAI/Gemini only.
    let native = instance.map_or_else(NativeToolsConfig::default, |instance| {
        instance.native_tools.clone()
    });
    let provider_type = instance.map(|instance| instance.resolve_type(provider_id));
    let model_has_web_search =
        aither_models::lookup(model_id).is_some_and(|info| info.has_ability(Ability::WebSearch));
    match provider_type {
        Some(ProviderType::Anthropic) => {
            request_parameters.native_tools.claude.web_search = model_has_web_search;
            request_parameters.native_tools.claude.web_fetch = native.web_fetch;
        }
        Some(ProviderType::Google) => {
            request_parameters.websearch = model_has_web_search;
            request_parameters.native_tools.gemini.url_context = native.web_fetch;
        }
        Some(ProviderType::OpenAI) => {
            request_parameters.websearch = model_has_web_search;
        }
        Some(ProviderType::Chatgpt) => {
            // Hosted search is included in the subscription. Codex slugs are
            // absent from aither-models, so the Ability::WebSearch gate would
            // always read false here.
            request_parameters.websearch = true;
        }
        Some(ProviderType::Custom) => {
            // A custom endpoint's support is decided by the backend — config
            // validation already guarantees this arm only when the provider
            // speaks the Responses API.
            request_parameters.websearch = native.web_search;
        }
        _ => {}
    }
    request_parameters
}

/// Provider candidates for `selector` in failover order: the provider the
/// selector names first, then every configured generic proxy able to serve
/// the model, ordered by provider id for a stable retry sequence.
fn provider_candidates(
    providers: Providers<'_>,
    selector: &ModelSelector,
) -> Vec<(String, ResolvedProvider)> {
    let mut candidates: Vec<(String, ResolvedProvider)> =
        resolve_model_selector(providers, selector)
            .map(|provider| (selector.provider_id().to_string(), provider))
            .into_iter()
            .collect();
    candidates.extend(providers.all().into_iter().filter(|(id, provider)| {
        id.as_str() != selector.provider_id()
            && provider.instance.is_valid(id)
            && provider.instance.is_generic_model_proxy(id)
            && provider.instance.can_serve_model(id, selector.model_id())
    }));
    candidates
}

/// Candidate provider id and instance configuration fingerprint at
/// `provider_attempt` for `selector`, used to skip `set_model` when only
/// request parameters or context blocks changed.
pub(super) fn candidate_provider_key(
    providers: Providers<'_>,
    selector: &ModelSelector,
    provider_attempt: usize,
) -> Option<(String, u64)> {
    use std::hash::{Hash, Hasher};

    let (provider_id, provider) = provider_candidates(providers, selector)
        .into_iter()
        .nth(provider_attempt)?;
    let mut hasher = std::hash::DefaultHasher::new();
    serde_json::to_string(&provider.instance)
        .unwrap_or_default()
        .hash(&mut hasher);
    Some((provider_id, hasher.finish()))
}

/// Number of runnable provider candidates for `selector`.
#[must_use]
pub fn provider_candidate_count(providers: Providers<'_>, selector: &str) -> usize {
    parse_model_selector(selector).map_or(0, |selector| {
        provider_candidates(providers, &selector).len()
    })
}

/// The concrete runtime produced by [`resolve_provider_runtime`].
#[derive(Debug)]
pub struct ResolvedProviderRuntime {
    /// Resolved provider identifier.
    pub provider_id: String,
    /// Configured LLM client for the provider.
    pub llm: ProviderLlm,
}

/// Resolve a model selector against `providers` into a usable provider
/// runtime, trying fallback candidates in order.
///
/// # Errors
///
/// Returns [`MayAgentError`] when no configured provider can serve the
/// selector or all candidates fail.
pub async fn resolve_provider_runtime(
    providers: Providers<'_>,
    selector: &ModelSelector,
    provider_attempt: usize,
    redactor: &SecretRedactor,
) -> Result<ResolvedProviderRuntime, MayAgentError> {
    let candidates = provider_candidates(providers, selector);
    let Some((provider_id, provider)) = candidates.get(provider_attempt) else {
        return Err(MayAgentError::MissingApiKey(err_no_provider(
            selector.model_id(),
        )));
    };
    let llm =
        build_cloud_provider_from_instance(provider_id, provider, selector.model_id(), redactor)
            .await?;

    Ok(ResolvedProviderRuntime {
        provider_id: provider_id.clone(),
        llm,
    })
}

/// Tier-resolved models for the `ask` terminal command, each carrying the
/// [`Parameters`] of its own provider instance and model.
///
/// `None` for a tier means no distinct model is configured and the session
/// model should answer that tier.
#[derive(Debug, Clone, Default)]
pub struct AskTierModels {
    /// Model for the flagship (`Advanced`) tier.
    pub flagship: Option<ModelSlot<ProviderLlm>>,
    /// Model for the balanced tier.
    pub balanced: Option<ModelSlot<ProviderLlm>>,
    /// Model for the fast tier.
    pub fast: Option<ModelSlot<ProviderLlm>>,
}

/// Resolves per-tier models for the `ask` command from the configured tier
/// defaults, building them concurrently and skipping tiers that resolve to
/// the session's own model.
///
/// # Errors
///
/// Returns [`MayAgentError`] when a configured tier selector references a
/// provider missing from `config` or its model fails to build.
pub async fn resolve_ask_tier_models(
    providers: Providers<'_>,
    session_provider_id: &str,
    session_model_id: &str,
    session_llm: &ProviderLlm,
    session_effort: Option<ReasoningEffort>,
    redactor: &SecretRedactor,
) -> Result<AskTierModels, MayAgentError> {
    let (flagship, balanced, fast) = futures_util::future::try_join3(
        resolve_ask_tier_model(
            providers,
            ModelTier::Advanced,
            session_provider_id,
            session_model_id,
            session_llm,
            session_effort,
            redactor,
        ),
        resolve_ask_tier_model(
            providers,
            ModelTier::Balanced,
            session_provider_id,
            session_model_id,
            session_llm,
            session_effort,
            redactor,
        ),
        resolve_ask_tier_model(
            providers,
            ModelTier::Fast,
            session_provider_id,
            session_model_id,
            session_llm,
            session_effort,
            redactor,
        ),
    )
    .await?;
    Ok(AskTierModels {
        flagship,
        balanced,
        fast,
    })
}

/// Builds the model configured for `tier` wrapped in the [`Parameters`] of
/// its own provider instance and configured tier effort. `None` means the
/// session model answers the tier: nothing is configured for it, or it
/// resolves to the session's own model with no distinct tier effort.
async fn resolve_ask_tier_model(
    providers: Providers<'_>,
    tier: ModelTier,
    session_provider_id: &str,
    session_model_id: &str,
    session_llm: &ProviderLlm,
    session_effort: Option<ReasoningEffort>,
    redactor: &SecretRedactor,
) -> Result<Option<ModelSlot<ProviderLlm>>, MayAgentError> {
    let Some(entry) = providers.tier_entries(tier).into_iter().next() else {
        return Ok(None);
    };
    let selector = entry.selector();
    let provider_id = selector.provider_id();
    let effort = entry.effort();
    let same_model = provider_id == session_provider_id && selector.model_id() == session_model_id;
    if same_model && (effort.is_none() || effort == session_effort) {
        return Ok(None);
    }
    let Some(provider) = providers.get(provider_id) else {
        return Err(MayAgentError::MissingApiKey(format!(
            "ask {tier:?} tier model '{selector}' references provider '{provider_id}', \
             which is not configured"
        )));
    };
    if let Some(effort) = effort {
        let provider_type = provider.instance.resolve_type(provider_id);
        may_config::effort::validate_model_effort(selector, Some(provider_type), effort)
            .map_err(|error| MayAgentError::Llm(error.to_string()))?;
    }
    let llm = if same_model {
        session_llm.clone()
    } else {
        build_cloud_provider_from_instance(provider_id, &provider, selector.model_id(), redactor)
            .await
            .map_err(|error| {
                MayAgentError::Llm(format!(
                    "failed to build ask {tier:?} tier model '{selector}': {error}"
                ))
            })?
    };
    Ok(Some(ModelSlot::new(
        llm,
        request_parameters_for(
            provider_id,
            Some(&provider.instance),
            selector.model_id(),
            effort,
        ),
    )))
}

/// Builds the configured compaction model wrapped in the [`Parameters`] of its
/// own provider instance. `None` means compaction runs on the session model:
/// no compaction model is configured, or it is the session's own model.
///
/// # Errors
///
/// Returns [`MayAgentError`] when the selector references a provider missing
/// from `config` or its model fails to build.
pub async fn resolve_compaction_model(
    providers: Providers<'_>,
    session_provider_id: &str,
    session_model_id: &str,
    redactor: &SecretRedactor,
) -> Result<Option<ModelSlot<ProviderLlm>>, MayAgentError> {
    let Some(selector) = providers.config().models.compaction_model.as_ref() else {
        return Ok(None);
    };
    let provider_id = selector.provider_id();
    if provider_id == session_provider_id && selector.model_id() == session_model_id {
        return Ok(None);
    }
    let Some(provider) = providers.get(provider_id) else {
        return Err(MayAgentError::MissingApiKey(format!(
            "compaction model '{selector}' references provider '{provider_id}', \
             which is not configured"
        )));
    };
    let llm =
        build_cloud_provider_from_instance(provider_id, &provider, selector.model_id(), redactor)
            .await
            .map_err(|error| {
                MayAgentError::Llm(format!(
                    "failed to build compaction model '{selector}': {error}"
                ))
            })?;
    Ok(Some(ModelSlot::new(
        llm,
        request_parameters_for(
            provider_id,
            Some(&provider.instance),
            selector.model_id(),
            None,
        ),
    )))
}

/// Builds a fast+balanced provider chain for background memory extraction.
///
/// # Errors
///
/// Returns [`MayAgentError`] when no candidate can be built: none is
/// configured, none names a provider `providers` holds (on a cloud home,
/// one not pushed yet), or none is authenticated.
pub async fn build_fast_provider_chain(
    providers: Providers<'_>,
    redactor: &SecretRedactor,
) -> Result<Vec<crate::memory::MemoryExtractionProvider>, MayAgentError> {
    let mut selectors = Vec::new();
    let mut seen = HashSet::new();
    for tier in [ModelTier::Fast, ModelTier::Balanced] {
        for selector in providers.tier(tier) {
            if seen.insert(selector.clone()) {
                selectors.push(selector);
            }
        }
    }

    if selectors.is_empty() {
        return Err(MayAgentError::MissingApiKey(
            ERR_NO_MODELS.trim().to_string(),
        ));
    }
    let first_model = selectors[0].model_id().to_string();

    let mut built = Vec::new();
    let mut last_error: Option<MayAgentError> = None;

    for selector in selectors {
        let provider_id = selector.provider_id().to_string();
        let Some(provider) = providers.get(&provider_id) else {
            tracing::warn!(
                provider_id = %provider_id,
                model = selector.model_id(),
                "memory extraction model names a provider that is not available"
            );
            last_error = Some(MayAgentError::MissingApiKey(err_no_provider(
                selector.model_id(),
            )));
            continue;
        };

        match build_cloud_provider_from_instance(
            &provider_id,
            &provider,
            selector.model_id(),
            redactor,
        )
        .await
        {
            Ok(llm) => built.push(crate::memory::MemoryExtractionProvider {
                provider_id: provider_id.clone(),
                model: selector.model_id().to_string(),
                llm,
            }),
            Err(error) => {
                tracing::warn!(
                    provider_id = %provider_id,
                    model = selector.model_id(),
                    error = %error,
                    "failed to initialize memory extraction provider candidate"
                );
                last_error = Some(error);
            }
        }
    }

    if built.is_empty() {
        return Err(last_error
            .unwrap_or_else(|| MayAgentError::MissingApiKey(err_no_provider(&first_model))));
    }

    Ok(built)
}

/// Build a `CloudProvider` from a resolved provider directly, behind the
/// secret redaction of `redactor`.
pub(super) async fn build_cloud_provider_from_instance(
    id: &str,
    provider: &ResolvedProvider,
    model: &str,
    redactor: &SecretRedactor,
) -> Result<ProviderLlm, MayAgentError> {
    bounded(
        PROVIDER_SETUP_TIMEOUT,
        Box::pin(build_cloud_provider_from_instance_inner(
            id, provider, model, redactor,
        )),
        |timeout| MayAgentError::ProviderTimeout {
            provider_id: id.to_string(),
            timeout,
        },
    )
    .await
}

/// [`build_cloud_provider_from_instance`] under its setup bound.
async fn build_cloud_provider_from_instance_inner(
    id: &str,
    provider: &ResolvedProvider,
    model: &str,
    redactor: &SecretRedactor,
) -> Result<ProviderLlm, MayAgentError> {
    let instance = &provider.instance;
    let provider_type = instance.resolve_type(id);
    let api_key = instance.api_key.as_deref().unwrap_or("");
    let base_url = instance.effective_base_url(id);

    // On a cloud home an OAuth provider uses what the fronting daemon
    // pushed, never a credential of this machine's own.
    if let Some(access) = &provider.access {
        return Ok(RedactedModel::new(
            SessionModel::Pushed(PushedModel::new(access.clone(), base_url, model)),
            redactor.clone(),
        ));
    }

    if provider_type.requires_api_key() && api_key.is_empty() {
        return Err(MayAgentError::MissingApiKey(err_api_key_required(id)));
    }

    let llm: CloudProvider = match provider_type {
        ProviderType::Anthropic => {
            let mut client = Claude::new(api_key)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT);
            if let Some(url) = base_url {
                client = client.with_base_url(url);
            }
            client.into()
        }
        ProviderType::Google => {
            let mut client = Gemini::new(api_key)
                .with_text_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT);
            if let Some(url) = base_url {
                client = client.with_base_url(url);
            }
            client.into()
        }
        ProviderType::Grok => {
            let Some(token) = crate::grok::get_access_token().await? else {
                return Err(MayAgentError::MissingApiKey(
                    "xAI Grok not authenticated. Use /login to sign in.".to_string(),
                ));
            };
            let mut client = OpenAI::new(&token)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT);
            if let Some(url) = base_url {
                client = client.with_base_url(url);
            }
            client.into()
        }
        ProviderType::OpenAI
        | ProviderType::Groq
        | ProviderType::Together
        | ProviderType::Mistral
        | ProviderType::XAI => {
            let mut client = OpenAI::new(api_key)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT);
            if let Some(url) = base_url {
                client = client.with_base_url(url);
            }
            client.into()
        }
        ProviderType::OpenRouter => OpenAI::openrouter(api_key)
            .with_model(model)
            .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT)
            .into(),
        ProviderType::DeepSeek => OpenAI::deepseek(api_key)
            .with_model(model)
            .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT)
            .into(),
        ProviderType::Copilot => {
            let credentials = match crate::copilot::get_copilot_credentials().await {
                Ok(Some(credentials)) => credentials,
                Ok(None) => {
                    return Err(MayAgentError::MissingApiKey(
                        "GitHub Copilot not authenticated. Use /config to set up OAuth."
                            .to_string(),
                    ));
                }
                Err(e) => {
                    if is_copilot_unauthorized(&e)
                        && let Err(clear_err) = clear_copilot_credentials().await
                    {
                        tracing::warn!(
                            "Failed to clear invalid Copilot credentials: {}",
                            clear_err
                        );
                    }
                    return Err(MayAgentError::CopilotToken(e));
                }
            };

            Copilot::new(credentials.token)
                .with_base_url(credentials.api_endpoint)
                .with_oauth_token(credentials.oauth_token)
                .with_model(model)
                .into()
        }
        ProviderType::Chatgpt => {
            let Some(credentials) = crate::chatgpt::load_credentials().await? else {
                return Err(MayAgentError::MissingApiKey(
                    "ChatGPT not authenticated. Use /config to set up OAuth.".to_string(),
                ));
            };
            let mut client = Codex::new(credentials, model).on_refresh(|rotated| {
                // Persist rotated credentials in the background; the refresh
                // token is single-use so losing it would force re-login.
                let rotated = rotated.clone();
                executor_core::spawn(async move {
                    if let Err(e) = crate::chatgpt::save_credentials(&rotated).await {
                        tracing::warn!("failed to persist rotated ChatGPT tokens: {e}");
                    }
                })
                .detach();
            });
            if let Some(url) = base_url {
                client = client.with_base_url(url);
            }
            client.into()
        }
        ProviderType::Ollama => {
            let url = base_url.unwrap_or("http://localhost:11434/v1");
            OpenAI::new(api_key)
                .with_base_url(url)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT)
                .into()
        }
        ProviderType::LMStudio => {
            let url = base_url.unwrap_or("http://127.0.0.1:1234/v1");
            OpenAI::new(api_key)
                .with_base_url(url)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT)
                .with_chat_completions_api()
                .into()
        }
        ProviderType::Quotio => {
            let url = base_url.unwrap_or("http://127.0.0.1:8317/v1");
            OpenAI::new(api_key)
                .with_base_url(url)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT)
                .with_chat_completions_api()
                .into()
        }
        ProviderType::Custom => {
            let url = base_url.ok_or_else(|| {
                MayAgentError::MissingApiKey(format!(
                    "Base URL required for custom provider '{id}'"
                ))
            })?;
            let client = OpenAI::new(api_key)
                .with_base_url(url)
                .with_model(model)
                .with_idle_timeout(HIGH_REASONING_STREAM_IDLE_TIMEOUT);
            match instance.api {
                Some(ProviderApi::Responses) => client.with_responses_api().into(),
                _ => client.with_chat_completions_api().into(),
            }
        }
    };

    Ok(RedactedModel::new(llm.into(), redactor.clone()))
}

fn is_copilot_unauthorized(err: &crate::copilot::CopilotTokenError) -> bool {
    matches!(
        err,
        crate::copilot::CopilotTokenError::Exchange(error)
            if error.status() == Some(401)
    )
}

#[cfg(test)]
mod tests {
    use aither_core::llm::model::ReasoningEffort;

    use super::*;
    use crate::config::MayConfig;

    #[test]
    fn request_parameters_for_google_session() {
        let mut instance = ProviderInstance::new(ProviderType::Google).with_api_key("key");
        instance.native_tools.web_search = true;
        instance.native_tools.web_fetch = true;

        let parameters = request_parameters_for(
            "google",
            Some(&instance),
            "gemini-3-flash-preview",
            Some(ReasoningEffort::High),
        );

        assert!(parameters.websearch);
        assert!(parameters.native_tools.gemini.url_context);
        assert!(!parameters.native_tools.claude.web_search);
        assert!(!parameters.native_tools.claude.web_fetch);
        assert_eq!(parameters.reasoning_effort, Some(ReasoningEffort::High));
    }

    #[test]
    fn reasoning_text_requested_follows_effort_and_anthropic_guard() {
        // Explicit effort asks for reasoning text on every provider.
        assert!(reasoning_text_requested(
            Some(ProviderType::Anthropic),
            "claude-opus-4-5",
            Some(ReasoningEffort::Low),
        ));
        // Effort "none" never asks — it exists to disable thinking.
        assert!(!reasoning_text_requested(
            Some(ProviderType::OpenAI),
            "gpt-5",
            Some(ReasoningEffort::None),
        ));
        // Without effort, a reasoning-by-default model gets its text on
        // non-Anthropic providers; Anthropic stays silent so asking cannot
        // turn thinking on for models whose default is off.
        assert!(reasoning_text_requested(
            Some(ProviderType::OpenAI),
            "gpt-5",
            None,
        ));
        assert!(!reasoning_text_requested(
            Some(ProviderType::Anthropic),
            "claude-opus-4-5",
            None,
        ));
        // A model without reasoning ability is never asked.
        assert!(!reasoning_text_requested(
            Some(ProviderType::OpenAI),
            "gpt-4o-mini",
            None,
        ));
    }

    #[test]
    fn request_parameters_for_chatgpt_defaults_web_search_on() {
        let instance = ProviderInstance::new(ProviderType::Chatgpt);
        let parameters = request_parameters_for("chatgpt", Some(&instance), "gpt-5", None);
        assert!(parameters.websearch);

        let mut fetch_only = ProviderInstance::new(ProviderType::Chatgpt);
        fetch_only.native_tools.web_fetch = true;
        let parameters = request_parameters_for("chatgpt", Some(&fetch_only), "gpt-5", None);
        assert!(parameters.websearch);
    }

    #[test]
    fn request_parameters_for_custom_responses_honors_web_search() {
        let mut instance =
            ProviderInstance::new(ProviderType::Custom).with_base_url("http://127.0.0.1:8787/v1");
        instance.api = Some(ProviderApi::Responses);
        let parameters = request_parameters_for("relay", Some(&instance), "o4-mini-high", None);
        assert!(!parameters.websearch);

        instance.native_tools.web_search = true;
        let parameters = request_parameters_for("relay", Some(&instance), "o4-mini-high", None);
        assert!(parameters.websearch);
    }

    #[test]
    fn request_parameters_set_no_prompt_cache_key() {
        for (id, provider_type) in [
            ("relay", ProviderType::Custom),
            ("chatgpt", ProviderType::Chatgpt),
            ("openai", ProviderType::OpenAI),
        ] {
            let instance = ProviderInstance::new(provider_type);
            let parameters = request_parameters_for(id, Some(&instance), "gpt-5", None);
            assert!(parameters.cache.openai.is_none(), "{id}");
        }
    }

    #[test]
    fn provider_validation_rejects_native_tools_without_responses_api() {
        let mut instance =
            ProviderInstance::new(ProviderType::Custom).with_base_url("http://127.0.0.1:8787/v1");
        instance.native_tools.web_search = true;
        assert!(instance.validate("relay").is_err());

        instance.api = Some(ProviderApi::Responses);
        assert!(instance.validate("relay").is_ok());

        // `api` on a non-custom provider is rejected as well.
        let mut openai = ProviderInstance::new(ProviderType::OpenAI).with_api_key("key");
        openai.api = Some(ProviderApi::Responses);
        assert!(openai.validate("openai").is_err());
    }

    #[test]
    fn request_parameters_for_anthropic_gates_on_model_ability() {
        let mut instance = ProviderInstance::new(ProviderType::Anthropic).with_api_key("key");
        instance.native_tools.web_fetch = true;

        let parameters = request_parameters_for(
            "anthropic",
            Some(&instance),
            "claude-sonnet-4-5-20250929",
            None,
        );
        assert!(parameters.native_tools.claude.web_search);
        assert!(parameters.native_tools.claude.web_fetch);
        assert!(!parameters.websearch);

        // A model without the WebSearch ability keeps the flag off.
        let parameters = request_parameters_for(
            "anthropic",
            Some(&instance),
            "claude-haiku-4-5-20251001",
            None,
        );
        assert!(!parameters.native_tools.claude.web_search);
        assert!(parameters.native_tools.claude.web_fetch);
    }

    #[test]
    fn session_selector_enables_native_web_search() {
        let mut config = MayConfig::default();
        let instance = ProviderInstance::new(ProviderType::Google).with_api_key("key");
        config.provider.insert("google".to_string(), instance);

        let selector = parse_model_selector("google::gemini-3-flash-preview").unwrap();
        let parameters = session_request_parameters(
            Providers::new(&config, &PushedProviders::default()),
            &selector,
            None,
        );
        assert!(parameters.websearch);
        assert!(aither_models::lookup(selector.model_id()).is_some());
    }

    #[tokio::test]
    async fn ask_tier_models_carry_their_own_providers_parameters() {
        let mut config = MayConfig::default();

        // Session provider: Google with hosted web tools enabled.
        let mut google = ProviderInstance::new(ProviderType::Google).with_api_key("google-key");
        google.native_tools.web_search = true;
        google.native_tools.web_fetch = true;
        config.upsert_provider("google", google);

        // Fast tier provider: a separate Anthropic instance.
        let mut anthropic =
            ProviderInstance::new(ProviderType::Anthropic).with_api_key("anthropic-key");
        anthropic.native_tools.web_search = true;
        anthropic.native_tools.web_fetch = true;
        config.upsert_provider("anthropic", anthropic);

        config
            .models
            .add_model(ModelTier::Fast, "claude-sonnet-4-5-20250929", "anthropic");
        // The balanced tier resolving to the session's own model is skipped.
        config
            .models
            .add_model(ModelTier::Balanced, "gemini-3-flash-preview", "google");

        let redactor = SecretRedactor::new(std::path::Path::new("/nonexistent"));
        let pushed = PushedProviders::default();
        let providers = Providers::new(&config, &pushed);
        let session_provider = providers.get("google").expect("google provider");
        let session_llm = build_cloud_provider_from_instance(
            "google",
            &session_provider,
            "gemini-3-flash-preview",
            &redactor,
        )
        .await
        .expect("session llm");

        let models = resolve_ask_tier_models(
            providers,
            "google",
            "gemini-3-flash-preview",
            &session_llm,
            Some(ReasoningEffort::High),
            &redactor,
        )
        .await
        .expect("tier models resolve");

        let fast = models.fast.expect("fast tier model is built");
        let parameters = &fast.parameters;
        // None of the Google session's flags reach the Claude tier model: it
        // carries only Claude's own `native_tools` for its instance, and no
        // reasoning effort.
        assert!(parameters.native_tools.claude.web_search);
        assert!(parameters.native_tools.claude.web_fetch);
        assert!(!parameters.websearch);
        assert!(!parameters.native_tools.gemini.url_context);
        assert!(parameters.reasoning_effort.is_none());

        assert!(models.balanced.is_none());
        assert!(models.flagship.is_none());
    }

    #[tokio::test]
    async fn ask_tier_models_apply_configured_effort_even_on_session_model() {
        let mut config = MayConfig::default();
        config.upsert_provider(
            "google",
            ProviderInstance::new(ProviderType::Google).with_api_key("google-key"),
        );
        config.models.fast = vec![TierModel::new(
            ModelSelector::new("google", "gemini-2.5-pro"),
            Some(ReasoningEffort::Low),
        )];
        config.models.balanced = vec![TierModel::new(
            ModelSelector::new("google", "gemini-2.5-pro"),
            Some(ReasoningEffort::Medium),
        )];
        let redactor = SecretRedactor::new(std::path::Path::new("/nonexistent"));
        let pushed = PushedProviders::default();
        let providers = Providers::new(&config, &pushed);
        let session_provider = providers.get("google").expect("google provider");
        let session_llm = build_cloud_provider_from_instance(
            "google",
            &session_provider,
            "gemini-2.5-pro",
            &redactor,
        )
        .await
        .expect("session llm");

        let models = resolve_ask_tier_models(
            providers,
            "google",
            "gemini-2.5-pro",
            &session_llm,
            Some(ReasoningEffort::High),
            &redactor,
        )
        .await
        .expect("tier models resolve");

        assert_eq!(
            models.fast.expect("fast slot").parameters.reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(
            models
                .balanced
                .expect("balanced slot")
                .parameters
                .reasoning_effort,
            Some(ReasoningEffort::Medium)
        );
        assert!(models.flagship.is_none());
    }

    #[tokio::test]
    async fn ask_tier_model_with_unknown_provider_fails() {
        let mut config = MayConfig::default();
        config.upsert_provider(
            "google",
            ProviderInstance::new(ProviderType::Google).with_api_key("google-key"),
        );
        config
            .models
            .add_model(ModelTier::Fast, "some-model", "ghost");

        let redactor = SecretRedactor::new(std::path::Path::new("/nonexistent"));
        let pushed = PushedProviders::default();
        let providers = Providers::new(&config, &pushed);
        let session_provider = providers.get("google").expect("google provider");
        let session_llm = build_cloud_provider_from_instance(
            "google",
            &session_provider,
            "gemini-3-flash-preview",
            &redactor,
        )
        .await
        .expect("session llm");

        let error = resolve_ask_tier_models(
            providers,
            "google",
            "gemini-3-flash-preview",
            &session_llm,
            None,
            &redactor,
        )
        .await
        .expect_err("an unknown tier provider must fail resolution");

        let message = error.to_string();
        assert!(message.contains("Fast"), "{message}");
        assert!(message.contains("ghost"), "{message}");
        assert!(message.contains("some-model"), "{message}");
    }

    #[test]
    fn high_reasoning_effort_gets_extended_stream_idle_timeout() {
        assert_eq!(stream_idle_timeout(None), STREAM_IDLE_TIMEOUT);
        assert_eq!(
            stream_idle_timeout(Some(ReasoningEffort::Medium)),
            STREAM_IDLE_TIMEOUT
        );
        assert_eq!(
            HIGH_REASONING_STREAM_IDLE_TIMEOUT,
            std::time::Duration::from_secs(600)
        );
        for effort in [
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            assert_eq!(
                stream_idle_timeout(Some(effort)),
                HIGH_REASONING_STREAM_IDLE_TIMEOUT
            );
        }
    }

    #[tokio::test]
    async fn first_event_timeout_retries_automatically_under_retry_policy() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let policy = RetryPolicy {
            max_retries: 2,
            initial_delay: std::time::Duration::from_millis(5),
            max_delay: std::time::Duration::from_millis(10),
            multiplier: 2,
        };
        let attempts_ref = attempts.clone();
        let mut stream = open_stream_with_idle_retry(
            move || -> Pin<Box<dyn Stream<Item = Result<LlmEvent, RedactedError<std::io::Error>>> + Send>> {
                let attempt = attempts_ref.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    Box::pin(futures_lite::stream::pending())
                } else {
                    Box::pin(futures_lite::stream::once(Ok(LlmEvent::Text(
                        "recovered".to_string(),
                    ))))
                }
            },
            std::time::Duration::from_millis(20),
            policy,
        )
        .await;

        let item = stream.next().await.expect("recovered event arrives");
        assert!(
            matches!(item, Ok(LlmEvent::Text(ref text)) if text == "recovered"),
            "{item:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn first_event_timeout_fails_after_exhausting_retries() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let policy = RetryPolicy {
            max_retries: 1,
            initial_delay: std::time::Duration::from_millis(5),
            max_delay: std::time::Duration::from_millis(10),
            multiplier: 2,
        };
        let attempts_ref = attempts.clone();
        let mut stream = open_stream_with_idle_retry(
            move || -> Pin<Box<dyn Stream<Item = Result<LlmEvent, RedactedError<std::io::Error>>> + Send>> {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                Box::pin(futures_lite::stream::pending())
            },
            std::time::Duration::from_millis(15),
            policy,
        )
        .await;

        let err = stream
            .next()
            .await
            .expect("timeout error arrives")
            .expect_err("exhausted retries return StreamTimeout");
        assert!(matches!(err, RedactedError::StreamTimeout(_)), "{err:?}");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stream_idle_timeout_aborts_stalled_stream() {
        let pending = Box::pin(futures_lite::stream::pending::<
            Result<LlmEvent, RedactedError<std::convert::Infallible>>,
        >());
        let mut timed = Box::pin(with_stream_idle_timeout(
            pending,
            std::time::Duration::from_millis(20),
        ));
        let item = timed
            .next()
            .await
            .expect("timed stream must yield a timeout error");
        assert!(
            matches!(item, Err(RedactedError::StreamTimeout(_))),
            "expected StreamTimeout, got {item:?}"
        );
        assert!(
            timed.next().await.is_none(),
            "stream must terminate after timeout"
        );
    }

    #[tokio::test]
    async fn redacted_model_forwards_generate_and_retry_policy_with_redaction() {
        use aither_core::llm::{Message, RetryPolicy};
        use schemars::JsonSchema;
        use serde::{Deserialize, Serialize};
        use std::sync::{Arc, Mutex};

        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        struct Echo {
            seen: String,
        }

        #[derive(Clone)]
        struct CapturingModel {
            seen: Arc<Mutex<Vec<String>>>,
            policy: RetryPolicy,
        }

        impl LanguageModel for CapturingModel {
            type Error = std::convert::Infallible;

            fn respond(
                &self,
                _request: LLMRequest,
            ) -> impl Stream<Item = Result<LlmEvent, Self::Error>> + Send {
                futures_lite::stream::empty()
            }

            #[allow(clippy::unused_async_trait_impl, reason = "the trait method is async")]
            async fn generate<T: JsonSchema + serde::de::DeserializeOwned + 'static>(
                &self,
                request: LLMRequest,
            ) -> Result<T, GenerateError<Self::Error>> {
                let text = format!("{request:?}");
                self.seen.lock().expect("lock").push(text.clone());
                let json = serde_json::json!({ "seen": text });
                Ok(serde_json::from_value(json).expect("deserialize echo"))
            }

            fn retry_policy(&self) -> RetryPolicy {
                self.policy
            }

            #[allow(clippy::unused_async_trait_impl, reason = "the trait method is async")]
            async fn profile(&self) -> Result<aither_core::llm::model::Profile, Self::Error> {
                Ok(aither_core::llm::model::Profile::new(
                    "test", "test", "test", "test", 8192,
                ))
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::secrets::SecretStore::in_memory(dir.path());
        store
            .set("API_TOKEN", "super-secret-value-12345")
            .expect("store secret");

        let seen = Arc::new(Mutex::new(Vec::new()));
        let policy = RetryPolicy::default();
        let inner = CapturingModel {
            seen: seen.clone(),
            policy,
        };
        let redacted = RedactedModel::new(inner, SecretRedactor::over(store, None));
        assert_eq!(redacted.retry_policy(), policy);

        let echo: Echo = redacted
            .generate(LLMRequest::new(vec![Message::user(
                "send super-secret-value-12345 please",
            )]))
            .await
            .expect("generate succeeds");
        assert!(
            !echo.seen.contains("super-secret-value-12345"),
            "{}",
            echo.seen
        );
        assert!(echo.seen.contains("API_TOKEN"), "{}", echo.seen);
        assert_eq!(seen.lock().expect("lock").len(), 1);
    }
}
