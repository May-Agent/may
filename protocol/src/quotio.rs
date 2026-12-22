//! The Quotio account-quota section of a session usage report.
//!
//! These are May's display-facing wire types, converted from the schema-2
//! snapshot the `quotio` helper emits. They carry public account and quota
//! metadata only; credentials, host actions and OS-permission details stay at
//! the helper boundary.

use std::collections::BTreeMap;

/// Whether collection produced a complete snapshot, a partial one, or none.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum QuotioCollectionStatus {
    /// Every selected provider returned valid data.
    Available,
    /// Some providers failed; the snapshot contains the successful accounts.
    Partial,
    /// No usable snapshot was produced.
    Unavailable,
}

/// The schema-2 snapshot data May renders.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioSnapshot {
    /// Host id the helper reported.
    pub host_id: String,
    /// Host platform the helper reported.
    pub host_platform: String,
    /// Host state revision.
    pub revision: u64,
    /// When the helper serialized this snapshot.
    pub generated_at: String,
    /// Resolved logical accounts, in helper order.
    pub accounts: Vec<QuotioAccount>,
    /// Quota observations keyed to accounts by `account_id`.
    pub usage: Vec<QuotioAccountUsage>,
    /// Explicit logical-account redirects, the only account aliasing clients may use.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub account_redirects: BTreeMap<String, String>,
    /// Provider-level failures not attached to an account.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_issues: BTreeMap<String, QuotioIssue>,
}

/// One logical account the helper resolved.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioAccount {
    /// Stable opaque logical account id.
    pub id: String,
    /// Provider id.
    pub provider_id: String,
    /// Render-ready display name chosen by the host.
    pub display_name: String,
    /// Explicit user label when one exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_label: Option<String>,
    /// Whether the account is enabled.
    pub enabled: bool,
    /// Whether one of its sources is the provider's selected CLI account.
    pub active: bool,
}

/// Quota freshness of one account observation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum QuotioFreshness {
    /// The host has not loaded quota for this account yet.
    NotLoaded,
    /// The observation is fresh.
    Fresh,
    /// The observation is cached past its freshness window.
    Stale,
    /// The observation is unavailable.
    Unavailable,
}

/// Quota attached to one logical account.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioAccountUsage {
    /// Logical account id this observation belongs to.
    pub account_id: String,
    /// Observation freshness.
    pub freshness: QuotioFreshness,
    /// Original provider fetch time; never use `generated_at` for data age.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    /// Cache expiry when the helper states one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Subscription or plan name when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Metrics in the host's presentation order.
    pub metrics: Vec<QuotioMetric>,
    /// Account-scoped issue, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<QuotioIssue>,
    /// Host-computed summary May may display but must not recompute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<QuotioUsageSummary>,
}

/// A safe provider/account failure description.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioIssue {
    /// Fixed machine-readable failure code.
    pub code: String,
    /// Whether retrying may succeed.
    pub retryable: bool,
}

/// Host-computed quota summary.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioUsageSummary {
    /// Summary of session-only windows.
    pub session_only: QuotioSummaryTotals,
    /// Summary across all windows.
    pub combined: QuotioSummaryTotals,
    /// Up to two metrics the host selected for compact display.
    pub pair: Vec<QuotioSummaryMetric>,
}

/// Lowest and average remaining percentages over one metric set.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioSummaryTotals {
    /// Lowest remaining percentage; null means unknown.
    pub lowest_remaining_percent: Option<f64>,
    /// Average remaining percentage; null means unknown.
    pub average_remaining_percent: Option<f64>,
}

/// One compact summary metric selected by the host.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioSummaryMetric {
    /// Metric display name.
    pub display_name: String,
    /// Remaining percentage; null means unknown, not zero.
    pub remaining_percent: Option<f64>,
}

/// One quota metric.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioMetric {
    /// Stable host metric id.
    pub id: String,
    /// Host grouping label when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Render-ready metric name.
    pub display_name: String,
    /// Typed quota state.
    pub quota: QuotioQuota,
    /// Numeric amounts when the provider supplies them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amounts: Option<QuotioAmounts>,
    /// Numeric consumption when the provider supplies it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumption: Option<QuotioConsumption>,
    /// Exact reset timestamp when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Length of one quota period in seconds when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    /// Reset precision marker; currently `day` when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_precision: Option<String>,
    /// Provider reset wording when no exact timestamp is available or useful.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_description: Option<String>,
    /// Metric observation time.
    pub fetched_at: String,
    /// Where the observation came from and how confident it is.
    pub provenance: QuotioProvenance,
    /// Provider display note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Typed quota value.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum QuotioQuota {
    /// Quota is unknown; never render it as zero.
    Unknown,
    /// Quota is measured and available.
    Available {
        /// Used percentage.
        used_percent: f64,
        /// Remaining percentage.
        remaining_percent: f64,
    },
    /// Quota is exhausted.
    Exhausted {
        /// Used percentage, contractually 100.
        used_percent: f64,
        /// Remaining percentage, contractually 0.
        remaining_percent: f64,
    },
    /// Quota is unlimited.
    Unlimited,
    /// Quota is disabled by the provider or account state.
    Disabled,
    /// A numeric usage cap in the stated unit.
    Limit {
        /// Cap amount.
        amount: f64,
        /// Amount unit.
        unit: String,
    },
    /// A future quota state May does not interpret.
    #[serde(other)]
    Other,
}

/// Numeric quota amounts.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioAmounts {
    /// Remaining amount.
    pub remaining: f64,
    /// Limit when finite and known.
    pub limit: Option<f64>,
    /// Amount unit.
    pub unit: String,
}

/// Numeric quota consumption.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioConsumption {
    /// Amount consumed.
    pub used: f64,
    /// Amount unit.
    pub unit: String,
}

/// Confidence in a metric observation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum QuotioConfidence {
    /// Exact provider data.
    Exact,
    /// Estimated provider data.
    Estimated,
    /// Unknown confidence.
    Unknown,
}

/// Provenance of one quota metric.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioProvenance {
    /// Source adapter or observation channel.
    pub source: String,
    /// Confidence in the observation.
    pub confidence: QuotioConfidence,
}

/// The Quotio section of `/usage`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotioUsageReport {
    /// Collection status.
    pub status: QuotioCollectionStatus,
    /// Safe detail for partial or unavailable collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Snapshot when one was produced, including for partial collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<QuotioSnapshot>,
}
