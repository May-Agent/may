//! Schema-2 wire decoding and conversion into May's display-facing types.

use std::collections::{BTreeMap, HashSet};

use may_protocol::quotio::{
    QuotioAccount, QuotioAccountUsage, QuotioConsumption, QuotioIssue, QuotioMetric,
    QuotioProvenance, QuotioSnapshot, QuotioSummaryMetric, QuotioSummaryTotals, QuotioUsageSummary,
};
use serde::{Deserialize, Deserializer};

use crate::{QuotioError, safe_display_text};

#[derive(Debug, Deserialize)]
pub struct WireSnapshot {
    pub(crate) host: WireHost,
    pub(crate) revision: u64,
    pub(crate) generated_at: jiff::Timestamp,
    pub(crate) accounts: Vec<WireAccount>,
    pub(crate) usage: Vec<WireUsage>,
    #[serde(default)]
    pub(crate) account_redirects: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) provider_issues: BTreeMap<String, WireIssue>,
}

#[derive(Debug, Deserialize)]
pub struct WireHost {
    pub(crate) id: String,
    pub(crate) platform: String,
    pub(crate) api_versions: Vec<u64>,
    #[serde(rename = "capabilities")]
    pub(crate) _capabilities: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct WireAccount {
    pub(crate) id: String,
    pub(crate) provider_id: String,
    pub(crate) display_name: String,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) user_label: Option<String>,
    #[serde(rename = "identity")]
    pub(crate) _identity: WireIdentity,
    pub(crate) enabled: bool,
    #[serde(rename = "state")]
    pub(crate) _state: String,
    #[serde(rename = "sources")]
    pub(crate) sources: Vec<WireSource>,
    #[serde(rename = "actions")]
    pub(crate) _actions: Vec<WireAction>,
    pub(crate) active: bool,
}

#[derive(Debug, Deserialize)]
pub struct WireIdentity {
    #[serde(rename = "evidence")]
    pub(crate) _evidence: String,
    #[serde(rename = "username")]
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) _username: Option<String>,
    #[serde(rename = "email")]
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) _email: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WireAction {
    #[serde(rename = "kind")]
    pub(crate) _kind: String,
    #[serde(rename = "available")]
    pub(crate) _available: bool,
    #[serde(rename = "reason")]
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) _reason: Option<String>,
    #[serde(rename = "interaction")]
    pub(crate) _interaction: String,
}

#[derive(Debug, Deserialize)]
pub struct WireSource {
    pub(crate) id: String,
    #[serde(rename = "origin")]
    pub(crate) _origin: String,
    #[serde(rename = "kind")]
    pub(crate) _kind: String,
    #[serde(rename = "location")]
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) _location: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) selected: bool,
    #[serde(rename = "state")]
    pub(crate) _state: String,
    #[serde(rename = "refresh_owner")]
    pub(crate) _refresh_owner: String,
    #[serde(rename = "issue")]
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) _issue: Option<WireIssue>,
    #[serde(rename = "actions")]
    pub(crate) _actions: Vec<WireAction>,
}

#[derive(Debug, Deserialize)]
pub struct WireUsage {
    pub(crate) account_id: String,
    pub(crate) freshness: may_protocol::quotio::QuotioFreshness,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) fetched_at: Option<jiff::Timestamp>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) expires_at: Option<jiff::Timestamp>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) plan: Option<String>,
    pub(crate) metrics: Vec<WireMetric>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) issue: Option<WireIssue>,
    #[serde(default)]
    pub(crate) summary: Option<WireUsageSummary>,
}

#[derive(Debug, Deserialize)]
pub struct WireMetric {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) group: Option<String>,
    pub(crate) display_name: String,
    pub(crate) quota: may_protocol::quotio::QuotioQuota,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) amounts: Option<WireAmounts>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) consumption: Option<WireConsumption>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) resets_at: Option<jiff::Timestamp>,
    #[serde(default)]
    pub(crate) window_seconds: Option<u64>,
    #[serde(default)]
    pub(crate) reset_precision: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) reset_description: Option<String>,
    pub(crate) fetched_at: jiff::Timestamp,
    pub(crate) provenance: may_protocol::quotio::QuotioProvenance,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WireIssue {
    pub(crate) code: String,
    pub(crate) retryable: bool,
    #[serde(deserialize_with = "required_nullable")]
    #[serde(rename = "action")]
    pub(crate) _action: Option<WireAction>,
}

#[derive(Debug, Deserialize)]
pub struct WireUsageSummary {
    pub(crate) session_only: WireSummaryTotals,
    pub(crate) combined: WireSummaryTotals,
    pub(crate) pair: Vec<WireSummaryMetric>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct WireSummaryTotals {
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) lowest: Option<f64>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) average: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct WireSummaryMetric {
    pub(crate) display_name: String,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) remaining_percent: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct WireConsumption {
    pub(crate) used: f64,
    pub(crate) unit: String,
}

#[derive(Debug, Deserialize)]
pub struct WireAmounts {
    pub(crate) remaining: f64,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) limit: Option<f64>,
    pub(crate) unit: String,
}

/// Deserialize a field the schema requires even when its value may be null.
fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Decode stdout after checking that its `schema_version` is exactly two.
///
/// # Errors
/// Fails for invalid JSON, a missing schema version, any schema other than 2,
/// or a schema-2 shape that violates required fields.
pub fn decode_snapshot(stdout: &str) -> Result<QuotioSnapshot, QuotioError> {
    let value: serde_json::Value = serde_json::from_str(stdout)
        .map_err(|error| QuotioError::InvalidOutput(error.to_string()))?;
    let version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64);
    if version != Some(2) {
        return Err(QuotioError::UnsupportedSchema {
            version: version.unwrap_or(0),
        });
    }
    let wire: WireSnapshot = serde_json::from_value(value)
        .map_err(|error| QuotioError::InvalidOutput(error.to_string()))?;
    validate_snapshot(&wire)?;
    Ok(convert_snapshot(wire))
}

fn invalid_snapshot(reason: &'static str) -> QuotioError {
    QuotioError::InvalidOutput(format!("invalid snapshot: {reason}"))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_provider_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

fn valid_machine_code(value: &str) -> bool {
    valid_provider_id(value)
}

fn valid_issue(issue: &WireIssue) -> bool {
    valid_machine_code(&issue.code)
}

fn within_char_len(value: &str, max: usize) -> bool {
    let mut count = 0usize;
    for _ in value.chars() {
        count += 1;
        if count > max {
            return false;
        }
    }
    true
}

fn valid_display_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && within_char_len(value, max) && !value.chars().any(char::is_control)
}

fn valid_percent(value: Option<f64>) -> bool {
    value.is_none_or(|number| number.is_finite() && (0.0..=100.0).contains(&number))
}

fn valid_totals(totals: &WireSummaryTotals) -> bool {
    valid_percent(totals.lowest) && valid_percent(totals.average)
}

fn valid_summary(summary: &WireUsageSummary) -> bool {
    valid_totals(&summary.session_only)
        && valid_totals(&summary.combined)
        && (summary.pair.is_empty() || summary.pair.len() == 2)
        && summary.pair.iter().all(|metric| {
            valid_display_text(&metric.display_name, 512) && valid_percent(metric.remaining_percent)
        })
}

fn valid_quota(quota: &may_protocol::quotio::QuotioQuota) -> bool {
    use may_protocol::quotio::QuotioQuota;
    match quota {
        QuotioQuota::Unknown
        | QuotioQuota::Unlimited
        | QuotioQuota::Disabled
        | QuotioQuota::Other => true,
        QuotioQuota::Limit { amount, unit } => {
            amount.is_finite()
                && *amount > 0.0
                && !unit.trim().is_empty()
                && within_char_len(unit, 32)
                && !unit.chars().any(char::is_control)
        }
        QuotioQuota::Available {
            used_percent,
            remaining_percent,
        } => {
            used_percent.is_finite()
                && remaining_percent.is_finite()
                && (0.0..100.0).contains(used_percent)
                && *remaining_percent > 0.0
                && *remaining_percent <= 100.0
                && (used_percent + remaining_percent - 100.0).abs() < 1e-9
        }
        #[expect(
            clippy::float_cmp,
            reason = "schema-2 defines exhaustion with exact 100/0 sentinel values"
        )]
        QuotioQuota::Exhausted {
            used_percent,
            remaining_percent,
        } => *used_percent == 100.0 && *remaining_percent == 0.0,
    }
}

/// Validate the cross-resource invariants schema types alone cannot express.
fn validate_snapshot(wire: &WireSnapshot) -> Result<(), QuotioError> {
    if !valid_id(&wire.host.id)
        || !matches!(wire.host.platform.as_str(), "macos" | "linux" | "windows")
        || !wire.host.api_versions.contains(&2)
    {
        return Err(invalid_snapshot("incompatible_contract"));
    }

    let mut accounts = HashSet::new();
    let mut sources = HashSet::new();
    for account in &wire.accounts {
        if !valid_id(&account.id)
            || !accounts.insert(account.id.as_str())
            || !valid_provider_id(&account.provider_id)
            || !valid_display_text(&account.display_name, 512)
            || account
                .user_label
                .as_ref()
                .is_some_and(|label| !valid_display_text(label, 512))
        {
            return Err(invalid_snapshot("invalid_account"));
        }
        let mut selected = 0usize;
        for source in &account.sources {
            if !valid_id(&source.id) || !sources.insert(source.id.as_str()) {
                return Err(invalid_snapshot("invalid_source"));
            }
            if source.selected {
                selected += 1;
                if !source.enabled || !account.enabled {
                    return Err(invalid_snapshot("invalid_source"));
                }
            }
        }
        if selected > 1 {
            return Err(invalid_snapshot("invalid_account"));
        }
    }

    if wire.account_redirects.iter().any(|(old, target)| {
        !valid_id(old)
            || !valid_id(target)
            || accounts.contains(old.as_str())
            || !accounts.contains(target.as_str())
    }) {
        return Err(invalid_snapshot("invalid_account_redirect"));
    }

    if wire
        .provider_issues
        .iter()
        .any(|(provider, issue)| !valid_provider_id(provider) || !valid_issue(issue))
    {
        return Err(invalid_snapshot("invalid_provider_issue"));
    }

    let mut usages = HashSet::new();
    for usage in &wire.usage {
        if usage
            .issue
            .as_ref()
            .is_some_and(|issue| !valid_issue(issue))
        {
            return Err(invalid_snapshot("invalid_usage_issue"));
        }
        if usage
            .summary
            .as_ref()
            .is_some_and(|summary| !valid_summary(summary))
        {
            return Err(invalid_snapshot("invalid_usage_summary"));
        }
        if matches!(
            usage.freshness,
            may_protocol::quotio::QuotioFreshness::Fresh
                | may_protocol::quotio::QuotioFreshness::Stale
        ) && usage.fetched_at.is_none()
        {
            return Err(invalid_snapshot("invalid_usage_timestamp"));
        }
        if !accounts.contains(usage.account_id.as_str())
            || !usages.insert(usage.account_id.as_str())
        {
            return Err(invalid_snapshot("invalid_usage_account"));
        }

        let mut metrics = HashSet::new();
        for metric in &usage.metrics {
            if !valid_id(&metric.id)
                || !metrics.insert(metric.id.as_str())
                || !valid_quota(&metric.quota)
                || !valid_display_text(&metric.display_name, 512)
                || metric
                    .group
                    .as_ref()
                    .is_some_and(|group| !valid_display_text(group, 512))
                || metric.window_seconds == Some(0)
                || metric
                    .reset_precision
                    .as_ref()
                    .is_some_and(|precision| precision != "day")
                || metric
                    .reset_description
                    .as_ref()
                    .is_some_and(|description| !valid_display_text(description, 512))
            {
                return Err(invalid_snapshot("invalid_metric"));
            }
        }
    }
    Ok(())
}

fn convert_snapshot(wire: WireSnapshot) -> QuotioSnapshot {
    QuotioSnapshot {
        host_id: safe_display_text(&wire.host.id),
        host_platform: safe_display_text(&wire.host.platform),
        revision: wire.revision,
        generated_at: wire.generated_at.to_string(),
        accounts: wire.accounts.into_iter().map(convert_account).collect(),
        usage: wire.usage.into_iter().map(convert_usage).collect(),
        account_redirects: wire.account_redirects,
        provider_issues: wire
            .provider_issues
            .into_iter()
            .map(|(provider, issue)| (safe_display_text(&provider), convert_issue(&issue)))
            .collect(),
    }
}

fn convert_account(wire: WireAccount) -> QuotioAccount {
    QuotioAccount {
        id: wire.id,
        provider_id: safe_display_text(&wire.provider_id),
        display_name: safe_display_text(&wire.display_name),
        user_label: wire.user_label.map(|label| safe_display_text(&label)),
        enabled: wire.enabled,
        active: wire.active,
    }
}

fn convert_usage(wire: WireUsage) -> QuotioAccountUsage {
    QuotioAccountUsage {
        account_id: wire.account_id,
        freshness: wire.freshness,
        fetched_at: wire.fetched_at.map(|at| at.to_string()),
        expires_at: wire.expires_at.map(|at| at.to_string()),
        plan: wire.plan.map(|plan| safe_display_text(&plan)),
        metrics: wire.metrics.into_iter().map(convert_metric).collect(),
        issue: wire.issue.as_ref().map(convert_issue),
        summary: wire.summary.map(convert_summary),
    }
}

fn convert_quota(wire: may_protocol::quotio::QuotioQuota) -> may_protocol::quotio::QuotioQuota {
    use may_protocol::quotio::QuotioQuota;
    match wire {
        QuotioQuota::Limit { amount, unit } => QuotioQuota::Limit {
            amount,
            unit: safe_display_text(&unit),
        },
        quota => quota,
    }
}

fn convert_metric(wire: WireMetric) -> QuotioMetric {
    QuotioMetric {
        id: wire.id,
        group: wire.group.map(|group| safe_display_text(&group)),
        display_name: safe_display_text(&wire.display_name),
        quota: convert_quota(wire.quota),
        amounts: wire
            .amounts
            .map(|amounts| may_protocol::quotio::QuotioAmounts {
                remaining: amounts.remaining,
                limit: amounts.limit,
                unit: safe_display_text(&amounts.unit),
            }),
        consumption: wire.consumption.map(|consumption| QuotioConsumption {
            used: consumption.used,
            unit: safe_display_text(&consumption.unit),
        }),
        resets_at: wire.resets_at.map(|at| at.to_string()),
        window_seconds: wire.window_seconds,
        reset_precision: wire.reset_precision,
        reset_description: wire
            .reset_description
            .map(|description| safe_display_text(&description)),
        fetched_at: wire.fetched_at.to_string(),
        provenance: QuotioProvenance {
            source: safe_display_text(&wire.provenance.source),
            confidence: wire.provenance.confidence,
        },
        note: wire.note.map(|note| safe_display_text(&note)),
    }
}

fn convert_issue(wire: &WireIssue) -> QuotioIssue {
    QuotioIssue {
        code: safe_display_text(&wire.code),
        retryable: wire.retryable,
    }
}

fn convert_summary(wire: WireUsageSummary) -> QuotioUsageSummary {
    QuotioUsageSummary {
        session_only: convert_totals(wire.session_only),
        combined: convert_totals(wire.combined),
        pair: wire
            .pair
            .into_iter()
            .map(|metric| QuotioSummaryMetric {
                display_name: safe_display_text(&metric.display_name),
                remaining_percent: metric.remaining_percent,
            })
            .collect(),
    }
}

const fn convert_totals(wire: WireSummaryTotals) -> QuotioSummaryTotals {
    QuotioSummaryTotals {
        lowest_remaining_percent: wire.lowest,
        average_remaining_percent: wire.average,
    }
}

#[cfg(test)]
mod tests {
    use may_protocol::quotio::{QuotioConfidence, QuotioFreshness, QuotioQuota};

    use super::*;

    fn fixture(schema_version: u64) -> String {
        format!(
            r#"{{
  "schema_version": {schema_version},
  "host": {{"id":"host","platform":"macos","api_versions":[2],"capabilities":{{}}}},
  "revision": 7,
  "generated_at": "2026-01-01T00:00:00Z",
  "accounts": [{{
    "id":"acct","provider_id":"codex","display_name":"Codex","user_label":null,
    "identity":{{"evidence":"unknown","username":null,"email":null}},
    "enabled":true,"state":"ready","sources":[],"actions":[],"active":true
  }}],
  "usage": [{{
    "account_id":"acct","freshness":"stale","fetched_at":"2025-12-31T23:00:00Z",
    "expires_at":null,"plan":"pro","metrics":[{{
      "id":"session","display_name":"Session",
      "quota":{{"state":"available","used_percent":25.0,"remaining_percent":75.0}},
      "amounts":{{"remaining":75.0,"limit":100.0,"unit":"percent"}},
      "consumption":null,
      "resets_at":"2026-01-02T00:00:00Z","reset_description":null,
      "fetched_at":"2025-12-31T23:00:00Z",
      "provenance":{{"source":"codex_api","confidence":"estimated"}}
    }}],
    "issue":null,
    "summary":{{"session_only":{{"lowest":75.0,"average":75.0}},"combined":{{"lowest":75.0,"average":75.0}},"pair":[]}}
  }}],
  "provider_issues":{{"codex":{{"code":"transient","retryable":true,"action":null}}}}
}}"#
        )
    }

    #[test]
    fn schema2_fixture_decodes() {
        let snapshot = decode_snapshot(&fixture(2)).unwrap();
        assert_eq!(snapshot.host_id, "host");
        assert_eq!(snapshot.revision, 7);
        assert_eq!(snapshot.accounts.len(), 1);
        assert_eq!(snapshot.usage[0].freshness, QuotioFreshness::Stale);
        assert!(matches!(
            snapshot.usage[0].metrics[0].quota,
            QuotioQuota::Available {
                remaining_percent,
                ..
            } if (remaining_percent - 75.0).abs() < f64::EPSILON
        ));
        assert_eq!(
            snapshot.usage[0].metrics[0].provenance.confidence,
            QuotioConfidence::Estimated
        );
        assert_eq!(
            snapshot.usage[0]
                .summary
                .as_ref()
                .unwrap()
                .combined
                .lowest_remaining_percent,
            Some(75.0)
        );
    }

    #[test]
    fn schema1_is_rejected() {
        assert!(matches!(
            decode_snapshot(&fixture(1)),
            Err(QuotioError::UnsupportedSchema { version: 1 })
        ));
    }

    #[test]
    fn additive_fields_are_tolerated() {
        let mut json = fixture(2);
        json.insert_str(json.len() - 1, ",\"future_field\":{\"nested\":true}");
        assert!(decode_snapshot(&json).is_ok());
    }

    #[test]
    fn an_invalid_schema_timestamp_is_rejected() {
        let json = fixture(2).replace("2025-12-31T23:00:00Z", "not-a-timestamp");
        assert!(matches!(
            decode_snapshot(&json),
            Err(QuotioError::InvalidOutput(_))
        ));
    }

    #[test]
    fn a_missing_required_nullable_field_is_rejected() {
        let json = fixture(2).replace("\"amounts\":{", "\"amounts_removed\":{");
        assert!(matches!(
            decode_snapshot(&json),
            Err(QuotioError::InvalidOutput(_))
        ));
    }

    #[test]
    fn a_missing_required_field_may_not_render_is_still_rejected() {
        let json = fixture(2).replace("\"consumption\":null,", "");
        assert!(matches!(
            decode_snapshot(&json),
            Err(QuotioError::InvalidOutput(_))
        ));
    }

    #[test]
    fn consumption_is_preserved_in_the_display_wire_type() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["usage"][0]["metrics"][0]["consumption"] =
            serde_json::json!({"used":25.0,"unit":"percent"});
        let snapshot = decode_snapshot(&value.to_string()).unwrap();
        let consumption = snapshot.usage[0].metrics[0].consumption.as_ref().unwrap();
        assert_eq!(consumption.used, 25.0);
        assert_eq!(consumption.unit, "percent");
    }

    #[test]
    fn display_metadata_is_terminal_safe_at_the_boundary() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["accounts"][0]["display_name"] = serde_json::Value::String("Codex\u{202e}".into());
        value["usage"][0]["metrics"][0]["note"] =
            serde_json::Value::String("line\nnext\u{202e}".into());
        let snapshot = decode_snapshot(&value.to_string()).unwrap();
        assert_eq!(snapshot.accounts[0].display_name, "Codex");
        assert_eq!(
            snapshot.usage[0].metrics[0].note.as_deref(),
            Some("line next")
        );
    }

    #[test]
    fn an_explicit_redirect_to_a_live_account_is_accepted() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["account_redirects"] = serde_json::json!({"alias":"acct"});
        let snapshot = decode_snapshot(&value.to_string()).unwrap();
        assert_eq!(snapshot.usage[0].account_id, "acct");
        assert_eq!(
            snapshot.account_redirects.get("alias"),
            Some(&"acct".into())
        );
    }

    #[test]
    fn usage_must_reference_the_live_account_not_a_redirect_alias() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["usage"][0]["account_id"] = serde_json::Value::String("alias".into());
        value["account_redirects"] = serde_json::json!({"alias":"acct"});
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_usage_account")
        ));
    }

    #[test]
    fn a_redirect_to_a_missing_account_is_rejected() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["account_redirects"] = serde_json::json!({"alias":"missing"});
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_account_redirect")
        ));
    }

    #[test]
    fn non_machine_issue_codes_are_rejected() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["provider_issues"] =
            serde_json::json!({"codex":{"code":"Not A Code","retryable":true,"action":null}});
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_provider_issue")
        ));
    }

    #[test]
    fn fresh_usage_without_a_fetch_timestamp_is_rejected() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["usage"][0]["freshness"] = serde_json::Value::String("fresh".into());
        value["usage"][0]["fetched_at"] = serde_json::Value::Null;
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_usage_timestamp")
        ));
    }

    #[test]
    fn duplicate_metric_ids_are_rejected() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        let metric = value["usage"][0]["metrics"][0].clone();
        value["usage"][0]["metrics"]
            .as_array_mut()
            .unwrap()
            .push(metric);
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_metric")
        ));
    }

    #[test]
    fn inconsistent_quota_percentages_are_rejected() {
        let mut value: serde_json::Value = serde_json::from_str(&fixture(2)).unwrap();
        value["usage"][0]["metrics"][0]["quota"]["used_percent"] = serde_json::Value::from(30.0);
        assert!(matches!(
            decode_snapshot(&value.to_string()),
            Err(QuotioError::InvalidOutput(error)) if error.contains("invalid_metric")
        ));
    }

    #[test]
    fn an_unknown_future_quota_state_is_preserved_as_other() {
        let json = fixture(2).replace(
            "{\"state\":\"available\",\"used_percent\":25.0,\"remaining_percent\":75.0}",
            "{\"state\":\"future_state\",\"used_percent\":25.0}",
        );
        let snapshot = decode_snapshot(&json).unwrap();
        assert!(matches!(
            snapshot.usage[0].metrics[0].quota,
            QuotioQuota::Other
        ));
    }
}
