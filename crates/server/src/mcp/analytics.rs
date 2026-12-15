//
// Copyright (c) 2025-2026 rustmailer.com (https://rustmailer.com)
//
// This file is part of the Bichon Email Archiving Project
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! The community analytics engine (`run_analytics_query`).
//!
//! Scope rule (design §D): analytics accept `data:read:all` **or**
//! `account:manage:all` globally, and `data:read` *or* `account:manage` per
//! grant — the acceptance rule [`aggregate_accounts_with`] documents. Filtered
//! view sources contribute nothing (fail-closed): a view expands only into its
//! *unfiltered* sources, so an analytics query never reports messages the
//! viewer cannot open in full.
//!
//! Serde boundary: aggregations are composed as JSON specs and the result
//! tree comes back as JSON through the core wrapper
//! [`ENVELOPE_MANAGER::aggregate_scoped`], keeping `tantivy` out of this
//! crate's dependency graph. Tantivy/index faults surface as `InternalError`
//! and are mapped to JSON-RPC `-32603` by the caller.

use std::collections::HashSet;

use bichon_core::{
    account::access::aggregate_accounts_with,
    common::auth::ClientContext,
    error::BichonError,
    message::search::EmailSearchFilter,
    store::tantivy::{
        attachment::ATTACHMENT_MANAGER,
        envelope::ENVELOPE_MANAGER,
        fields::{
            F_ACCOUNT_ID, F_DATE, F_FROM, F_ID, F_REGULAR_ATTACHMENT_COUNT, F_SIZE,
        },
    },
    users::permissions::Permission,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::rpc::RpcError;

/// `top_senders` / `top_largest` / `top_recipients` result size: default 10,
/// hard cap 1000 (design §D).
const LIMIT_DEFAULT: u64 = 10;
const LIMIT_CAP: u64 = 1000;

/// `messages_per_period` bucket width: default one day, min one minute, max
/// one year (design §D).
const INTERVAL_DEFAULT: u64 = 86_400_000;
const INTERVAL_MIN: u64 = 60_000;
const INTERVAL_MAX: u64 = 31_536_000_000;

/// `top_recipients` is a capped stored-document scan, not an aggregation
/// (`to`/`cc`/`bcc` are not FAST fields and v1 adds no schema). The cap and
/// the `sampled` marker are part of the result object so clients know the
/// counts are lower bounds beyond the cap (design §D, open decision #4).
const RECIPIENT_SCAN_LIMIT: u64 = 1_000_000;

/// `per_account_breakdown` groups by account; 10,000 buckets cover any
/// realistic account count (design §D precedent: `total_emails_by_account`).
const ACCOUNT_TERMS_SIZE: u64 = 10_000;

/// `attachment_breakdown` keeps the top N buckets per dimension. The
/// underlying [`ATTACHMENT_MANAGER::collect_attachment_metadata`] terms
/// aggs run at size 1000; the engine reports the top 100 (design §D).
const ATTACHMENT_BREAKDOWN_TOP: usize = 100;

/// `attachment_breakdown` runs over the attachment index, which carries
/// account ids but no message date: the date/size/tag window does not apply
/// to this one metric. Stated in the result so clients are not misled.
const ATTACHMENT_SCOPE_NOTE: &str =
    "attachment_breakdown is account-scoped: the date/size/tag filters do not apply to it (the attachment index carries no message date)";

/// Run an aggregate analytics query over the caller's readable scope.
///
/// Output: a flat object keyed by metric name — `{"message_count": 42,
/// "top_senders": [...], ...}` — containing exactly the requested metrics.
pub fn run_analytics_query(
    context: &ClientContext,
    args: AnalyticsArgs,
) -> Result<Value, RpcError> {
    if args.metrics.is_empty() {
        return Err(RpcError::invalid_params(
            "metrics must contain at least one entry",
        ));
    }
    let (limit, interval_ms) = validate_bounds(args.limit, args.interval_ms)?;

    // ── Scope resolution (design §D) ───────────────────────────────────────
    let unrestricted = context.has_permission(None, Permission::DATA_READ_ALL)
        || context.has_permission(None, Permission::ACCOUNT_MANAGE_ALL);
    let can_read = |id: u64| {
        context.has_permission(Some(id), Permission::DATA_READ)
            || context.has_permission(Some(id), Permission::ACCOUNT_MANAGE)
    };
    let scope_ids = match aggregate_accounts_with(context, unrestricted, can_read) {
        Ok(ids) => ids,
        Err(error) => return Err(classify(error)),
    };

    let requested_ids: Option<Vec<u64>> = args
        .query
        .as_ref()
        .and_then(|query| query.account_ids.as_ref())
        .cloned();

    let effective: EffectiveScope = match scope_ids {
        // Unrestricted: the requested ids narrow the window only when the
        // caller can read every one of them; otherwise aggregate over
        // everything (which an unrestricted caller may see anyway — no leak,
        // no silent narrowing).
        None => match requested_ids {
            Some(ids) if ids.iter().copied().all(can_read) => {
                EffectiveScope::Accounts(ids.into_iter().collect())
            }
            _ => EffectiveScope::All,
        },
        // Scoped: a requested id outside the readable set is an auditable
        // rejection, never a silent narrowing.
        Some(set) => match requested_ids {
            Some(ids) => {
                let outside: Vec<u64> = ids
                    .iter()
                    .copied()
                    .filter(|id| !set.contains(id))
                    .collect();
                if !outside.is_empty() {
                    let listed: Vec<String> =
                        outside.iter().map(|id| id.to_string()).collect();
                    return Ok(super::tools::is_error_result(format!(
                        "no permission for account(s): {}",
                        listed.join(", ")
                    )));
                }
                EffectiveScope::Accounts(ids.into_iter().collect())
            }
            None => EffectiveScope::Accounts(set),
        },
    };

    // Empty effective scope is a legitimate "you may see nothing", not an
    // error: every requested metric gets its zero value.
    if let EffectiveScope::Accounts(ids) = &effective {
        if ids.is_empty() {
            let mut out = Map::new();
            for metric in &args.metrics {
                out.insert(
                    metric.name().to_string(),
                    zero_value(metric, interval_ms),
                );
            }
            return Ok(super::tools::structured_result(Value::Object(out)));
        }
    }

    let query = args.query.unwrap_or_default();
    let filter = EmailSearchFilter {
        since: query.since,
        before: query.before,
        account_ids: match &effective {
            EffectiveScope::All => None,
            EffectiveScope::Accounts(ids) => Some(ids.clone()),
        },
        mailbox_ids: query
            .mailbox_ids
            .as_ref()
            .map(|ids| ids.iter().copied().collect::<HashSet<u64>>()),
        min_size: query.min_size,
        max_size: query.max_size,
        has_attachment: query.has_attachment,
        tags: query
            .tags
            .as_ref()
            .map(|tags| tags.iter().cloned().collect::<HashSet<String>>()),
        ..Default::default()
    };

    // ── Aggregation metrics: one scoped+filtered query, one collector ─────
    let mut out = Map::new();
    let agg_spec = aggregate_spec(&args.metrics, limit, interval_ms, &query);
    if !agg_spec.is_empty() {
        let tree = match ENVELOPE_MANAGER.aggregate_scoped(
            None,
            filter.clone(),
            Value::Object(agg_spec),
        ) {
            Ok(tree) => tree,
            Err(error) => return Err(classify(error)),
        };
        for metric in &args.metrics {
            if let Some(value) = aggregate_metric_value(metric, &tree, interval_ms) {
                out.insert(metric.name().to_string(), value);
            }
        }
    }

    // ── Scan-backed and cross-index metrics ────────────────────────────────
    for metric in &args.metrics {
        match metric {
            Metric::TopLargest => {
                let docs = match ENVELOPE_MANAGER.top_docs_scoped(
                    None,
                    filter.clone(),
                    limit,
                ) {
                    Ok(docs) => docs,
                    Err(error) => return Err(classify(error)),
                };
                out.insert(metric.name().to_string(), Value::Array(docs));
            }
            Metric::TopRecipients => {
                let recipients = match ENVELOPE_MANAGER.recipient_counts_scoped(
                    None,
                    filter.clone(),
                    limit,
                ) {
                    Ok(recipients) => recipients,
                    Err(error) => return Err(classify(error)),
                };
                let entries: Vec<Value> = recipients
                    .into_iter()
                    .map(|(address, count)| {
                        json!({ "recipient": address, "count": count })
                    })
                    .collect();
                out.insert(
                    metric.name().to_string(),
                    json!({
                        "recipients": entries,
                        "sampled": true,
                        "scan_limit": RECIPIENT_SCAN_LIMIT,
                    }),
                );
            }
            Metric::AttachmentBreakdown => {
                // Account-scoped by construction (the attachment index has no
                // message date): the effective account set is the scope.
                let accounts = match &effective {
                    EffectiveScope::All => None,
                    EffectiveScope::Accounts(ids) => Some(ids.clone()),
                };
                let metadata = match ATTACHMENT_MANAGER.collect_attachment_metadata(
                    accounts,
                ) {
                    Ok(metadata) => metadata,
                    Err(error) => return Err(classify(error)),
                };
                out.insert(
                    metric.name().to_string(),
                    json!({
                        "extensions": top_groups(metadata.extensions),
                        "categories": top_groups(metadata.categories),
                        "content_types": top_groups(metadata.content_types),
                        "note": ATTACHMENT_SCOPE_NOTE,
                    }),
                );
            }
            _ => {}
        }
    }

    Ok(super::tools::structured_result(Value::Object(out)))
}

/// Argument-level bounds (design §D error behavior): `-32602` with the bound
/// in the message — never business-level `isError`.
fn validate_bounds(
    limit: Option<u64>,
    interval_ms: Option<u64>,
) -> Result<(u64, u64), RpcError> {
    let limit = limit.unwrap_or(LIMIT_DEFAULT);
    if limit > LIMIT_CAP {
        return Err(RpcError::invalid_params(format!(
            "limit exceeds the maximum of {LIMIT_CAP}"
        )));
    }
    let interval_ms = interval_ms.unwrap_or(INTERVAL_DEFAULT);
    if interval_ms < INTERVAL_MIN || interval_ms > INTERVAL_MAX {
        return Err(RpcError::invalid_params(format!(
            "interval_ms must be between {INTERVAL_MIN} and {INTERVAL_MAX}"
        )));
    }
    Ok((limit, interval_ms))
}

/// The resolved account window an aggregation runs over.
enum EffectiveScope {
    /// No account restriction (unrestricted caller, no usable request).
    All,
    /// Restricted to exactly these account ids.
    Accounts(HashSet<u64>),
}

/// Core faults inside the engine are server faults: every core call here
/// (scope resolution, the collector, the scans, the attachment metadata)
/// fails with `InternalError` on index/DB trouble, which maps to JSON-RPC
/// `-32603`. Business rejections (scope, permissions) are answered as
/// `isError` results before any core call, never as core errors.
fn classify(error: BichonError) -> RpcError {
    RpcError::internal(error.to_string())
}

/// The combined aggregation spec for all aggregation-shaped metrics, keyed by
/// a stable internal name per metric. Empty when no aggregation metric was
/// requested (the scan-backed metrics skip the collector entirely).
fn aggregate_spec(
    metrics: &[Metric],
    limit: u64,
    interval_ms: u64,
    query: &AnalyticsQuery,
) -> Map<String, Value> {
    let mut spec = Map::new();
    for metric in metrics {
        match metric {
            Metric::MessageCount => {
                spec.insert(
                    "message_count".into(),
                    json!({ "value_count": { "field": F_ID } }),
                );
            }
            Metric::SizeStats => {
                spec.insert(
                    "size_stats".into(),
                    json!({ "stats": { "field": F_SIZE } }),
                );
            }
            Metric::MessagesPerPeriod => {
                let mut histogram =
                    json!({ "histogram": { "field": F_DATE, "interval": interval_ms } });
                // Hard bounds clamp the bucket grid to the requested window
                // when both ends are given (design §D; the dashboard 30-day
                // histogram is the precedent). One-sided windows are carried
                // by the query filter alone.
                if let (Some(since), Some(before)) = (query.since, query.before) {
                    histogram["histogram"]["hard_bounds"] =
                        json!({ "min": since, "max": before });
                }
                spec.insert("messages_per_period".into(), histogram);
            }
            Metric::TopSenders => {
                spec.insert(
                    "top_senders".into(),
                    json!({ "terms": { "field": F_FROM, "size": limit } }),
                );
            }
            Metric::PerAccountBreakdown => {
                spec.insert(
                    "per_account_breakdown".into(),
                    json!({
                        "terms": { "field": F_ACCOUNT_ID, "size": ACCOUNT_TERMS_SIZE },
                        "aggs": {
                            "message_count": { "value_count": { "field": F_ID } },
                            "total_size": { "sum": { "field": F_SIZE } },
                        },
                    }),
                );
            }
            Metric::WithWithoutAttachment => {
                spec.insert(
                    "with_without_attachment".into(),
                    json!({
                        "range": {
                            "field": F_REGULAR_ATTACHMENT_COUNT,
                            "ranges": [
                                { "to": 1, "key": "no_attachment" },
                                { "from": 1, "key": "has_attachment" },
                            ],
                        },
                    }),
                );
            }
            Metric::DistinctSenders => {
                spec.insert(
                    "distinct_senders".into(),
                    json!({ "cardinality": { "field": F_FROM } }),
                );
            }
            Metric::SizePercentiles => {
                spec.insert(
                    "size_percentiles".into(),
                    json!({
                        "percentiles": {
                            "field": F_SIZE,
                            "percents": [50.0, 90.0, 95.0, 99.0],
                        },
                    }),
                );
            }
            // Scan-backed / cross-index metrics have no place in the
            // envelope-index collector spec.
            Metric::TopLargest
            | Metric::TopRecipients
            | Metric::AttachmentBreakdown => {}
        }
    }
    spec
}

/// Extract one aggregation metric's output value from the result tree, or
/// `None` when the metric is not aggregation-shaped (scan-backed metrics are
/// handled by the caller).
fn aggregate_metric_value(
    metric: &Metric,
    tree: &Value,
    interval_ms: u64,
) -> Option<Value> {
    match metric {
        Metric::MessageCount => Some(json!(
            single_metric(tree, "message_count").map(|value| value as u64).unwrap_or(0)
        )),
        Metric::DistinctSenders => Some(json!(
            single_metric(tree, "distinct_senders").map(|value| value as u64).unwrap_or(0)
        )),
        Metric::SizeStats => {
            let stats = tree.get("size_stats")?;
            Some(json!({
                "count": stats.get("count").and_then(Value::as_u64).unwrap_or(0),
                "sum": stats.get("sum").and_then(Value::as_f64).map(|v| v as u64),
                "min": stats.get("min").and_then(Value::as_f64).map(|v| v as u64),
                "max": stats.get("max").and_then(Value::as_f64).map(|v| v as u64),
                "avg": stats.get("avg").and_then(Value::as_f64),
            }))
        }
        Metric::MessagesPerPeriod => {
            let mut buckets = Vec::new();
            if let Some(entries) = tree
                .get("messages_per_period")
                .and_then(|result| result.get("buckets"))
                .and_then(Value::as_array)
            {
                for entry in entries {
                    if let (Some(key), Some(count)) = (
                        entry.get("key").and_then(Value::as_f64),
                        entry.get("doc_count").and_then(Value::as_u64),
                    ) {
                        buckets.push(json!({
                            "timestamp_ms": key as i64,
                            "count": count,
                        }));
                    }
                }
            }
            // Histogram buckets arrive in key order; sort defensively so the
            // output is deterministic even if tantivy reorders.
            buckets.sort_by(|a, b| {
                a.get("timestamp_ms")
                    .and_then(Value::as_i64)
                    .cmp(&b.get("timestamp_ms").and_then(Value::as_i64))
            });
            Some(json!({
                "interval_ms": interval_ms,
                "buckets": buckets,
            }))
        }
        Metric::TopSenders => {
            let mut senders = Vec::new();
            if let Some(entries) = tree
                .get("top_senders")
                .and_then(|result| result.get("buckets"))
                .and_then(Value::as_array)
            {
                for entry in entries {
                    if let (Some(sender), Some(count)) = (
                        entry.get("key").and_then(Value::as_str),
                        entry.get("doc_count").and_then(Value::as_u64),
                    ) {
                        senders.push(json!({ "sender": sender, "count": count }));
                    }
                }
            }
            Some(json!(senders))
        }
        Metric::PerAccountBreakdown => {
            let mut accounts = Vec::new();
            if let Some(entries) = tree
                .get("per_account_breakdown")
                .and_then(|result| result.get("buckets"))
                .and_then(Value::as_array)
            {
                for entry in entries {
                    let account_id = entry.get("key").and_then(Value::as_u64)?;
                    let message_count = entry
                        .get("message_count")
                        .and_then(|sub| sub.get("value"))
                        .and_then(Value::as_f64)
                        .map(|v| v as u64)
                        .unwrap_or(0);
                    let total_size = entry
                        .get("total_size")
                        .and_then(|sub| sub.get("value"))
                        .and_then(Value::as_f64)
                        .map(|v| v as u64)
                        .unwrap_or(0);
                    accounts.push(json!({
                        "account_id": account_id,
                        "message_count": message_count,
                        "total_size": total_size,
                    }));
                }
            }
            Some(json!(accounts))
        }
        Metric::WithWithoutAttachment => {
            let mut without = 0u64;
            let mut with = 0u64;
            if let Some(entries) = tree
                .get("with_without_attachment")
                .and_then(|result| result.get("buckets"))
                .and_then(Value::as_array)
            {
                for entry in entries {
                    let count = entry.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
                    match entry.get("key").and_then(Value::as_str) {
                        Some("no_attachment") => without = count,
                        Some("has_attachment") => with = count,
                        _ => {}
                    }
                }
            }
            Some(json!({
                "without_attachment": without,
                "with_attachment": with,
            }))
        }
        Metric::SizePercentiles => {
            let mut percentiles = Map::new();
            let targets = [("p50", 50.0_f64), ("p90", 90.0), ("p95", 95.0), ("p99", 99.0)];
            if let Some(values) = tree
                .get("size_percentiles")
                .and_then(|result| result.get("values"))
                .and_then(Value::as_object)
            {
                for (name, target) in targets {
                    // Keyed percentiles key the map by the percentile's
                    // string form; match numerically so "50" and "50.0" both
                    // resolve.
                    let value = values
                        .iter()
                        .find(|(key, _)| key.parse::<f64>().ok() == Some(target))
                        .map(|(_, value)| value.clone())
                        .unwrap_or(Value::Null);
                    percentiles.insert(name.to_string(), value);
                }
            } else {
                for (name, _) in targets {
                    percentiles.insert(name.to_string(), Value::Null);
                }
            }
            Some(Value::Object(percentiles))
        }
        Metric::TopLargest | Metric::TopRecipients | Metric::AttachmentBreakdown => None,
    }
}

/// The `value` of a single-metric aggregation result (`value_count`,
/// `cardinality`, ...), if present.
fn single_metric(tree: &Value, name: &str) -> Option<f64> {
    tree.get(name)?.get("value")?.as_f64()
}

/// Top N attachment breakdown groups (the terms buckets arrive count-desc).
fn top_groups(groups: Vec<bichon_core::dashboard::Group>) -> Vec<Value> {
    groups
        .into_iter()
        .take(ATTACHMENT_BREAKDOWN_TOP)
        .map(|group| json!({ "key": group.key, "count": group.count }))
        .collect()
}

/// The zero value of one metric for an empty effective scope (design §D:
/// "message_count: 0 and zero-value metrics, not an error").
fn zero_value(metric: &Metric, interval_ms: u64) -> Value {
    match metric {
        Metric::MessageCount => json!(0),
        Metric::SizeStats => {
            json!({ "count": 0, "sum": 0, "min": null, "max": null, "avg": null })
        }
        Metric::MessagesPerPeriod => {
            json!({ "interval_ms": interval_ms, "buckets": [] })
        }
        Metric::TopSenders => json!([]),
        Metric::PerAccountBreakdown => json!([]),
        Metric::WithWithoutAttachment => {
            json!({ "without_attachment": 0, "with_attachment": 0 })
        }
        Metric::TopLargest => json!([]),
        Metric::DistinctSenders => json!(0),
        Metric::SizePercentiles => {
            json!({ "p50": null, "p90": null, "p95": null, "p99": null })
        }
        Metric::AttachmentBreakdown => json!({
            "extensions": [],
            "categories": [],
            "content_types": [],
            "note": ATTACHMENT_SCOPE_NOTE,
        }),
        Metric::TopRecipients => json!({
            "recipients": [],
            "sampled": true,
            "scan_limit": RECIPIENT_SCAN_LIMIT,
        }),
    }
}

// ── Arguments ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsArgs {
    /// The window/filter (maps 1:1 onto `EmailSearchFilter` fields).
    #[serde(default)]
    pub query: Option<AnalyticsQuery>,
    /// The metrics to compute; at least one (schema `minItems: 1`, enforced
    /// engine-side too).
    pub metrics: Vec<Metric>,
    /// For `top_senders` / `top_largest` / `top_recipients`; default 10,
    /// cap 1000.
    #[serde(default)]
    pub limit: Option<u64>,
    /// For `messages_per_period`; default 86400000 (1 day), min 60000,
    /// max 31536000000 (1 year).
    #[serde(default)]
    pub interval_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsQuery {
    /// Epoch milliseconds, inclusive.
    #[serde(default)]
    pub since: Option<i64>,
    /// Epoch milliseconds, exclusive.
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub account_ids: Option<Vec<u64>>,
    #[serde(default)]
    pub mailbox_ids: Option<Vec<u64>>,
    #[serde(default)]
    pub min_size: Option<u64>,
    #[serde(default)]
    pub max_size: Option<u64>,
    #[serde(default)]
    pub has_attachment: Option<bool>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// The 11 analytics metrics. An unknown name fails deserialization →
/// `-32602` listing the accepted names (schema enum).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub enum Metric {
    #[serde(rename = "message_count")]
    MessageCount,
    #[serde(rename = "size_stats")]
    SizeStats,
    #[serde(rename = "messages_per_period")]
    MessagesPerPeriod,
    #[serde(rename = "top_senders")]
    TopSenders,
    #[serde(rename = "per_account_breakdown")]
    PerAccountBreakdown,
    #[serde(rename = "with_without_attachment")]
    WithWithoutAttachment,
    #[serde(rename = "top_largest")]
    TopLargest,
    #[serde(rename = "distinct_senders")]
    DistinctSenders,
    #[serde(rename = "size_percentiles")]
    SizePercentiles,
    #[serde(rename = "attachment_breakdown")]
    AttachmentBreakdown,
    #[serde(rename = "top_recipients")]
    TopRecipients,
}

impl Metric {
    /// The wire name — also the output key in the result object.
    pub fn name(&self) -> &'static str {
        match self {
            Metric::MessageCount => "message_count",
            Metric::SizeStats => "size_stats",
            Metric::MessagesPerPeriod => "messages_per_period",
            Metric::TopSenders => "top_senders",
            Metric::PerAccountBreakdown => "per_account_breakdown",
            Metric::WithWithoutAttachment => "with_without_attachment",
            Metric::TopLargest => "top_largest",
            Metric::DistinctSenders => "distinct_senders",
            Metric::SizePercentiles => "size_percentiles",
            Metric::AttachmentBreakdown => "attachment_breakdown",
            Metric::TopRecipients => "top_recipients",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_enum_accepts_exactly_the_eleven_names() {
        for name in [
            "message_count",
            "size_stats",
            "messages_per_period",
            "top_senders",
            "per_account_breakdown",
            "with_without_attachment",
            "top_largest",
            "distinct_senders",
            "size_percentiles",
            "attachment_breakdown",
            "top_recipients",
        ] {
            let metric: Metric = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(metric.name(), name);
        }
        // Unknown names are rejected (the -32602 surface).
        assert!(serde_json::from_str::<Metric>("\"message_counts\"").is_err());
        assert!(serde_json::from_str::<Metric>("\"MessageCount\"").is_err());
    }

    #[test]
    fn args_reject_unknown_properties_and_empty_metrics_shape() {
        let minimal: AnalyticsArgs =
            serde_json::from_value(json!({ "metrics": ["message_count"] })).unwrap();
        assert_eq!(minimal.metrics.len(), 1);
        assert!(minimal.query.is_none());

        // Unknown top-level property.
        assert!(
            serde_json::from_value::<AnalyticsArgs>(
                json!({ "metrics": ["message_count"], "limitX": 5 })
            )
            .is_err()
        );
        // Unknown property inside the query object.
        assert!(
            serde_json::from_value::<AnalyticsArgs>(json!({
                "metrics": ["message_count"],
                "query": { "text": "no text search in analytics v1" },
            }))
            .is_err()
        );
        // Unknown metric name inside the list.
        assert!(
            serde_json::from_value::<AnalyticsArgs>(
                json!({ "metrics": ["message_count", "bogus"] })
            )
            .is_err()
        );
    }

    #[test]
    fn bounds_enforcement() {
        assert_eq!(validate_bounds(None, None).unwrap(), (10, 86_400_000));
        assert_eq!(validate_bounds(Some(1000), Some(60_000)).unwrap(), (1000, 60_000));
        assert_eq!(validate_bounds(None, Some(31_536_000_000)).unwrap().1, 31_536_000_000);

        let err = validate_bounds(Some(1001), None).unwrap_err();
        assert_eq!(err.code, super::super::rpc::INVALID_PARAMS);
        assert!(err.message.contains("1000"));

        let err = validate_bounds(None, Some(59_999)).unwrap_err();
        assert!(err.message.contains('6'));
        let err = validate_bounds(None, Some(31_536_000_001)).unwrap_err();
        assert!(err.message.contains("31536000000"));
    }

    #[test]
    fn aggregation_spec_covers_requested_metrics_only() {
        let query = AnalyticsQuery::default();
        let spec = aggregate_spec(
            &[Metric::MessageCount, Metric::TopLargest],
            10,
            86_400_000,
            &query,
        );
        assert!(spec.contains_key("message_count"));
        assert!(!spec.contains_key("top_senders"));
        // Scan-backed metrics contribute nothing to the collector spec.
        let spec = aggregate_spec(&[Metric::TopLargest, Metric::TopRecipients], 10, 86_400_000, &query);
        assert!(spec.is_empty());

        // messages_per_period carries hard bounds only with both ends.
        let query = AnalyticsQuery {
            since: Some(100),
            before: Some(200),
            ..Default::default()
        };
        let spec = aggregate_spec(&[Metric::MessagesPerPeriod], 10, 3600, &query);
        assert_eq!(
            spec["messages_per_period"]["histogram"]["hard_bounds"],
            json!({ "min": 100, "max": 200 })
        );
        let spec = aggregate_spec(&[Metric::MessagesPerPeriod], 10, 3600, &AnalyticsQuery::default());
        assert!(spec["messages_per_period"]["histogram"].get("hard_bounds").is_none());
    }

    #[test]
    fn result_tree_parsing() {
        // A synthetic result tree in tantivy's serialized shape.
        let tree = json!({
            "message_count": { "value": 42.0 },
            "distinct_senders": { "value": 7.0 },
            "size_stats": { "count": 42, "sum": 1000.0, "min": 1.0, "max": 99.0, "avg": 23.8 },
            "messages_per_period": {
                "buckets": [
                    { "key": 1700000000000.0, "doc_count": 3 },
                    { "key": 1700086400000.0, "doc_count": 5 },
                ]
            },
            "top_senders": {
                "buckets": [
                    { "key": "a@example.test", "doc_count": 10 },
                    { "key": "b@example.test", "doc_count": 4 },
                ],
                "sum_other_doc_count": 2,
            },
            "per_account_breakdown": {
                "buckets": [
                    { "key": 1, "doc_count": 30,
                      "message_count": { "value": 30.0 }, "total_size": { "value": 500.0 } },
                    { "key": 2, "doc_count": 12,
                      "message_count": { "value": 12.0 }, "total_size": { "value": 500.0 } },
                ],
            },
            "with_without_attachment": {
                "buckets": [
                    { "key": "no_attachment", "doc_count": 30 },
                    { "key": "has_attachment", "doc_count": 12 },
                ]
            },
            "size_percentiles": {
                "values": { "50": 10.0, "90": 80.0, "95": 90.0, "99": 99.0 }
            },
        });

        assert_eq!(
            aggregate_metric_value(&Metric::MessageCount, &tree, 0),
            Some(json!(42))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::DistinctSenders, &tree, 0),
            Some(json!(7))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::SizeStats, &tree, 0),
            Some(json!({ "count": 42, "sum": 1000, "min": 1, "max": 99, "avg": 23.8 }))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::MessagesPerPeriod, &tree, 3600),
            Some(json!({
                "interval_ms": 3600,
                "buckets": [
                    { "timestamp_ms": 1700000000000i64, "count": 3 },
                    { "timestamp_ms": 1700086400000i64, "count": 5 },
                ]
            }))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::TopSenders, &tree, 0),
            Some(json!([
                { "sender": "a@example.test", "count": 10 },
                { "sender": "b@example.test", "count": 4 },
            ]))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::PerAccountBreakdown, &tree, 0),
            Some(json!([
                { "account_id": 1, "message_count": 30, "total_size": 500 },
                { "account_id": 2, "message_count": 12, "total_size": 500 },
            ]))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::WithWithoutAttachment, &tree, 0),
            Some(json!({ "without_attachment": 30, "with_attachment": 12 }))
        );
        assert_eq!(
            aggregate_metric_value(&Metric::SizePercentiles, &tree, 0),
            Some(json!({ "p50": 10.0, "p90": 80.0, "p95": 90.0, "p99": 99.0 }))
        );
        // Scan-backed metrics are not parsed from the tree.
        assert!(aggregate_metric_value(&Metric::TopLargest, &tree, 0).is_none());
    }

    #[test]
    fn zero_values_cover_every_metric() {
        for metric in [
            Metric::MessageCount,
            Metric::SizeStats,
            Metric::MessagesPerPeriod,
            Metric::TopSenders,
            Metric::PerAccountBreakdown,
            Metric::WithWithoutAttachment,
            Metric::TopLargest,
            Metric::DistinctSenders,
            Metric::SizePercentiles,
            Metric::AttachmentBreakdown,
            Metric::TopRecipients,
        ] {
            let value = zero_value(&metric, 86_400_000);
            assert!(!value.is_null(), "{} must have a zero value", metric.name());
        }
        assert_eq!(zero_value(&Metric::MessageCount, 0), json!(0));
        assert_eq!(
            zero_value(&Metric::TopRecipients, 0),
            json!({ "recipients": [], "sampled": true, "scan_limit": 1000000 })
        );
    }
}