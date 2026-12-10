use ares_store::tenants::TenantDb;
use axum::{extract::Request, middleware::Next, response::Response};
use cordis::{Context, Service, ServiceInitFuture};
use parking_lot::Mutex;
use std::sync::Arc;

pub async fn track_usage(mut req: Request, next: Next) -> Response {
    let (tenant_id, api_key_id) = req
        .extensions()
        .get::<ares_types::models::TenantContext>()
        .map(|c| (c.tenant_id.clone(), c.api_key_id.clone()))
        .map(|(tid, kid)| (Some(tid), kid))
        .unwrap_or((None, None));
    let tenant_db = req.extensions().get::<Arc<TenantDb>>().cloned();

    let usage = tenant_id
        .as_ref()
        .map(|tid| UsageContext::new(tid.clone()).with_api_key(api_key_id.clone()));
    if let Some(ref usage) = usage {
        req.extensions_mut().insert(usage.clone());
    }

    // Wall-clock time of the metered request, from entry to the response head
    // (for a streamed body: to the first byte). Written to
    // `usage_events.duration_ms`; without it the column stayed at its default 0
    // on every HTTP row.
    let started = std::time::Instant::now();
    let response = next.run(req).await;
    let duration_ms = elapsed_ms(started.elapsed());

    // Snapshot path is authoritative (handlers record success explicitly).
    // Header fallback revives the dead path for emitters that only set
    // metering headers via `usage_response`: parse them when no snapshot
    // was recorded. Failed runs persist with success=false, never skipped.
    // Recording needs both tenant context and the tenant DB; absent either,
    // the request was unauthenticated or the middleware is not tenant-scoped.
    let snapshot = usage
        .as_ref()
        .and_then(|u| u.snapshot())
        .or_else(|| parse_metering_headers(response.headers()));
    if let (Some(snapshot), Some(tid), Some(db)) = (snapshot, tenant_id, tenant_db) {
        let tenant_id = usage.as_ref().map(|u| u.tenant_id.clone()).unwrap_or(tid);
        let api_key_id = usage.as_ref().and_then(|u| u.api_key_id.clone());
        tokio::spawn(async move {
            // Quota counters ride the same persist step as the event row:
            // the gate reads the caches, so a request that writes only the
            // row is never counted (ares#96).
            if let Err(error) = record_usage_params(
                &tenant_id,
                api_key_id.as_deref(),
                &snapshot,
                duration_ms,
                &db,
            )
            .await
            {
                // A lost usage row is a billing gap: never silent. The text names
                // the database fault only; no request content reaches this path.
                tracing::error!(error = %error, "usage event not recorded");
            }
        });
    }

    response
}

/// Parsed metering fields from response headers (no database I/O).
/// Public: named in `UsageContext::record`/`snapshot` signatures, and `UsageContext` is public.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeteringSnapshot {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub token_count: i64,
    pub model_name: Option<String>,
    pub agent_name: Option<String>,
    pub provider_name: Option<String>,
    pub success: bool,
    pub counts_source: Option<String>,
    /// Failure class of a failed run (`usage_events.reason_code`); `None` on success.
    pub reason_code: Option<String>,
}

/// Request-scoped usage metering, interceptable via Cordis `with_intercept`.
///
/// `api_key_id` threads per-key attribution from the verified API key
/// (`TenantContext.api_key_id`) to the `usage_events.api_key_id` column.
/// `None` for non-key writers (scheduler/trigger/pipeline leave it NULL).
#[derive(Debug)]
pub struct UsageContext {
    pub tenant_id: String,
    pub api_key_id: Option<String>,
    snapshot: Arc<Mutex<Option<MeteringSnapshot>>>,
}

impl Clone for UsageContext {
    fn clone(&self) -> Self {
        Self {
            tenant_id: self.tenant_id.clone(),
            api_key_id: self.api_key_id.clone(),
            snapshot: Arc::clone(&self.snapshot),
        }
    }
}

impl UsageContext {
    pub fn new(tenant_id: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            api_key_id: None,
            snapshot: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_api_key(mut self, api_key_id: Option<String>) -> Self {
        self.api_key_id = api_key_id;
        self
    }

    pub fn record(&self, snapshot: MeteringSnapshot) {
        *self.snapshot.lock() = Some(snapshot);
    }

    pub fn snapshot(&self) -> Option<MeteringSnapshot> {
        self.snapshot.lock().clone()
    }
}

impl Service for UsageContext {
    fn name(&self) -> &'static str {
        "usage_context"
    }

    fn init(&self, _ctx: &Arc<Context>) -> ServiceInitFuture<'_> {
        Box::pin(async { Ok(None) })
    }

    fn check(&self) -> bool {
        true
    }
}

/// Bind parameters for a usage_events INSERT (no database I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageEventParams {
    pub tenant_id: String,
    pub request_count: i32,
    pub token_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub model_name: Option<String>,
    pub agent_name: Option<String>,
    pub provider_name: Option<String>,
    pub success: bool,
    pub counts_source: Option<String>,
    pub api_key_id: Option<String>,
    pub reason_code: Option<String>,
    /// Wall-clock request time in whole milliseconds (see [`elapsed_ms`]).
    pub duration_ms: i64,
}

/// A request's duration as whole milliseconds, rounded up: a request that took
/// any time at all is never recorded as 0 (0 means "not measured").
pub(crate) fn elapsed_ms(elapsed: std::time::Duration) -> i64 {
    i64::try_from(elapsed.as_nanos().div_ceil(1_000_000)).unwrap_or(i64::MAX)
}

/// Returns true when any metering header is present.
pub(crate) fn has_metering_headers(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("x-input-tokens")
        || headers.contains_key("x-output-tokens")
        || headers.contains_key("x-model-name")
        || headers.contains_key("x-agent-name")
        || headers.contains_key("x-provider-name")
        || headers.contains_key("x-success")
        || headers.contains_key("x-counts-source")
}

/// Maps a completion status to the `success` bind. Only `completed` bills as
/// success; every other status (`failed`, `error`, `cancelled`) is failure.
/// Parses the `x-success` header. Missing means success (backwards compat for
/// emitters that predate the flag); explicit `false`/`0` means failure.
pub(crate) fn parse_success_header(headers: &axum::http::HeaderMap) -> bool {
    !matches!(
        headers
            .get("x-success")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("false" | "0" | "failed" | "error")
    )
}

/// Parses the `x-counts-source` header (`reported`/`estimated`/`unknown`).
/// Anything else (including missing) maps to `None` so old rows stay NULL.
pub(crate) fn parse_counts_source_header(headers: &axum::http::HeaderMap) -> Option<String> {
    match headers
        .get("x-counts-source")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("reported") => Some("reported".to_string()),
        Some("estimated") => Some("estimated".to_string()),
        Some("unknown") => Some("unknown".to_string()),
        _ => None,
    }
}

/// Parses metering headers into a snapshot, or `None` when no metering headers are set.
pub(crate) fn parse_metering_headers(headers: &axum::http::HeaderMap) -> Option<MeteringSnapshot> {
    if !has_metering_headers(headers) {
        return None;
    }

    let input_tokens: i64 = headers
        .get("x-input-tokens")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let output_tokens: i64 = headers
        .get("x-output-tokens")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);

    Some(MeteringSnapshot {
        input_tokens,
        output_tokens,
        token_count: input_tokens + output_tokens,
        model_name: headers
            .get("x-model-name")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string()),
        agent_name: headers
            .get("x-agent-name")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string()),
        provider_name: headers
            .get("x-provider-name")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string()),
        success: parse_success_header(headers),
        counts_source: parse_counts_source_header(headers),
        // The header fallback carries no failure class.
        reason_code: None,
    })
}

/// Extracts metering data from response headers (alias for [`parse_metering_headers`]).
// Test-only: exercised solely by the metering tests below.
#[cfg(test)]
pub(crate) fn extract_metering_from_response(
    headers: &axum::http::HeaderMap,
) -> Option<MeteringSnapshot> {
    parse_metering_headers(headers)
}

/// Builds INSERT bind parameters from a tenant id and metering snapshot.
// Test-only: exercised solely by the metering tests below.
#[cfg(test)]
pub(crate) fn usage_event_params(tenant_id: &str, snapshot: &MeteringSnapshot) -> UsageEventParams {
    usage_event_params_with_key(tenant_id, None, snapshot, 0)
}

/// Builds INSERT bind parameters with per-key attribution.
/// `api_key_id=None` for non-key writers (scheduler/trigger/pipeline).
pub(crate) fn usage_event_params_with_key(
    tenant_id: &str,
    api_key_id: Option<&str>,
    snapshot: &MeteringSnapshot,
    duration_ms: i64,
) -> UsageEventParams {
    UsageEventParams {
        tenant_id: tenant_id.to_string(),
        request_count: 1,
        token_count: snapshot.token_count,
        input_tokens: snapshot.input_tokens,
        output_tokens: snapshot.output_tokens,
        model_name: snapshot.model_name.clone(),
        agent_name: snapshot.agent_name.clone(),
        provider_name: snapshot.provider_name.clone(),
        success: snapshot.success,
        counts_source: snapshot.counts_source.clone(),
        api_key_id: api_key_id.map(|s| s.to_string()),
        reason_code: snapshot.reason_code.clone(),
        duration_ms,
    }
}

/// Reads intercepted [`UsageContext`] and maps its snapshot to INSERT params,
/// threading per-key attribution from the context.
// Test-only: exercised solely by the metering tests below.
#[cfg(test)]
pub(crate) fn usage_event_params_from_ctx(ctx: &Arc<Context>) -> Option<UsageEventParams> {
    let usage = ctx.get::<UsageContext>()?;
    let snapshot = usage.snapshot()?;
    Some(usage_event_params_with_key(
        &usage.tenant_id,
        usage.api_key_id.as_deref(),
        &snapshot,
        0,
    ))
}

async fn record_usage_params(
    tenant_id: &str,
    api_key_id: Option<&str>,
    snapshot: &MeteringSnapshot,
    duration_ms: i64,
    db: &TenantDb,
) -> Result<(), Box<dyn std::error::Error>> {
    let params = usage_event_params_with_key(tenant_id, api_key_id, snapshot, duration_ms);

    // Record usage event.
    // Use runtime `sqlx::query` (not the `query!` macro) so downstream
    // crates don't need DATABASE_URL at compile time or a `.sqlx` cache.
    // Library crates that ship via crates.io cannot rely on a live DB
    // or bundled cache being available to their consumers.
    sqlx::query(
        "INSERT INTO usage_events (id, tenant_id, source, request_count, token_count, input_tokens, output_tokens, model_name, agent_name, provider_name, success, counts_source, api_key_id, reason_code, duration_ms, created_at) VALUES ($1, $2, 'http', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(params.tenant_id)
    .bind(params.request_count)
    .bind(params.token_count)
    .bind(params.input_tokens)
    .bind(params.output_tokens)
    .bind(params.model_name)
    .bind(params.agent_name)
    .bind(params.provider_name)
    .bind(params.success)
    .bind(params.counts_source)
    .bind(params.api_key_id)
    .bind(params.reason_code)
    .bind(params.duration_ms)
    .bind(chrono::Utc::now().timestamp())
    .execute(db.pool())
    .await?;
    // The gate reads the caches, not the event row: without this increment
    // the request is recorded but never counted, and no quota can deny.
    // Same `+=` writer `record_usage_event` uses — one increment per
    // request, matching the `request_count` of the row above.
    db.increment_quota_counters(
        tenant_id,
        params.request_count.max(0) as u64,
        params.token_count.max(0) as u64,
    )
    .await
    .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                name.parse::<HeaderName>().expect("header name"),
                value.parse::<HeaderValue>().expect("header value"),
            );
        }
        headers
    }

    #[test]
    fn has_metering_headers_false_when_empty() {
        assert!(!has_metering_headers(&HeaderMap::new()));
    }

    #[test]
    fn has_metering_headers_true_for_input_tokens() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-input-tokens",
            "10"
        )])));
    }

    #[test]
    fn has_metering_headers_true_for_output_tokens() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-output-tokens",
            "5"
        )])));
    }

    #[test]
    fn has_metering_headers_true_for_model_name() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-model-name",
            "gpt-4"
        )])));
    }

    #[test]
    fn has_metering_headers_true_for_agent_name() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-agent-name",
            "router"
        )])));
    }

    #[test]
    fn has_metering_headers_true_for_provider_name() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-provider-name",
            "openai"
        )])));
    }

    #[test]
    fn has_metering_headers_true_when_all_core_fields_present() {
        let headers = headers_with(&[
            ("x-input-tokens", "1"),
            ("x-model-name", "gpt-4"),
            ("x-output-tokens", "2"),
            ("x-provider-name", "openai"),
        ]);
        assert!(has_metering_headers(&headers));
    }

    #[test]
    fn parse_metering_headers_none_without_headers() {
        assert_eq!(parse_metering_headers(&HeaderMap::new()), None);
    }

    #[test]
    fn parse_metering_headers_sums_tokens() {
        let headers = headers_with(&[
            ("x-input-tokens", "12"),
            ("x-output-tokens", "8"),
            ("x-model-name", "gpt-4"),
        ]);

        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert_eq!(snapshot.input_tokens, 12);
        assert_eq!(snapshot.output_tokens, 8);
        assert_eq!(snapshot.token_count, 20);
        assert_eq!(snapshot.model_name.as_deref(), Some("gpt-4"));
    }

    #[test]
    fn parse_metering_headers_defaults_missing_numeric_fields_to_zero() {
        let headers = headers_with(&[("x-agent-name", "router")]);

        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert_eq!(snapshot.input_tokens, 0);
        assert_eq!(snapshot.output_tokens, 0);
        assert_eq!(snapshot.token_count, 0);
        assert_eq!(snapshot.agent_name.as_deref(), Some("router"));
    }

    #[test]
    fn parse_metering_headers_invalid_numeric_values_default_to_zero() {
        let headers = headers_with(&[
            ("x-input-tokens", "not-a-number"),
            ("x-output-tokens", "also-bad"),
            ("x-provider-name", "anthropic"),
        ]);

        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert_eq!(snapshot.input_tokens, 0);
        assert_eq!(snapshot.output_tokens, 0);
        assert_eq!(snapshot.token_count, 0);
        assert_eq!(snapshot.provider_name.as_deref(), Some("anthropic"));
    }

    #[test]
    fn parse_metering_headers_includes_all_optional_fields() {
        let headers = headers_with(&[
            ("x-input-tokens", "1"),
            ("x-output-tokens", "2"),
            ("x-model-name", "m"),
            ("x-agent-name", "a"),
            ("x-provider-name", "p"),
        ]);

        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert_eq!(snapshot.model_name.as_deref(), Some("m"));
        assert_eq!(snapshot.agent_name.as_deref(), Some("a"));
        assert_eq!(snapshot.provider_name.as_deref(), Some("p"));
    }

    #[test]
    fn extract_metering_from_response_delegates_to_parser() {
        let headers = headers_with(&[("x-input-tokens", "4"), ("x-output-tokens", "6")]);

        let snapshot = extract_metering_from_response(&headers).expect("snapshot");
        assert_eq!(snapshot.token_count, 10);
    }

    #[test]
    fn extract_metering_from_response_none_without_headers() {
        assert_eq!(extract_metering_from_response(&HeaderMap::new()), None);
    }

    #[test]
    fn usage_event_params_maps_snapshot_fields() {
        let snapshot = MeteringSnapshot {
            input_tokens: 3,
            output_tokens: 7,
            token_count: 10,
            model_name: Some("test-model".to_string()),
            agent_name: Some("agent".to_string()),
            provider_name: Some("openai".to_string()),
            success: true,
            counts_source: Some("reported".to_string()),
            reason_code: None,
        };

        let params = usage_event_params("tenant-abc", &snapshot);
        assert_eq!(params.tenant_id, "tenant-abc");
        assert_eq!(params.request_count, 1);
        assert_eq!(params.token_count, 10);
        assert_eq!(params.input_tokens, 3);
        assert_eq!(params.output_tokens, 7);
        assert_eq!(params.model_name.as_deref(), Some("test-model"));
        assert_eq!(params.agent_name.as_deref(), Some("agent"));
        assert_eq!(params.provider_name.as_deref(), Some("openai"));
    }

    #[test]
    fn usage_event_params_with_zero_tokens() {
        let snapshot = MeteringSnapshot {
            input_tokens: 0,
            output_tokens: 0,
            token_count: 0,
            model_name: None,
            agent_name: None,
            provider_name: Some("anthropic".to_string()),
            success: false,
            counts_source: Some("estimated".to_string()),
            reason_code: None,
        };

        let params = usage_event_params("t", &snapshot);
        assert_eq!(params.token_count, 0);
        assert_eq!(params.model_name, None);
        assert_eq!(params.provider_name.as_deref(), Some("anthropic"));
    }

    #[test]
    fn record_usage_early_return_when_no_metering() {
        let snapshot = parse_metering_headers(&HeaderMap::new());
        assert_eq!(snapshot, None);
    }

    #[test]
    fn usage_context_readable_via_cordis_intercept() {
        let root = cordis::Context::new_root();
        let child = root.with_intercept(UsageContext::new("acme"));
        let retrieved = child
            .get::<UsageContext>()
            .expect("intercept must make UsageContext readable");
        assert_eq!(retrieved.tenant_id, "acme");
        assert_eq!(retrieved.snapshot(), None);
    }

    #[test]
    fn usage_context_record_then_params_from_ctx() {
        let root = cordis::Context::new_root();
        let child = root.with_intercept(UsageContext::new("acme"));
        let usage = child
            .get::<UsageContext>()
            .expect("intercept must make UsageContext readable");
        usage.record(MeteringSnapshot {
            input_tokens: 3,
            output_tokens: 7,
            token_count: 10,
            model_name: Some("gpt".into()),
            agent_name: Some("bot".into()),
            provider_name: Some("openai".into()),
            success: true,
            counts_source: Some("reported".to_string()),
            reason_code: None,
        });
        let params = usage_event_params_from_ctx(&child).expect("recorded snapshot");
        assert_eq!(params.tenant_id, "acme");
        assert_eq!(params.token_count, 10);
        assert!(params.success);
        assert_eq!(params.counts_source.as_deref(), Some("reported"));
    }

    #[test]
    fn usage_event_params_from_ctx_none_without_intercept() {
        let root = cordis::Context::new_root();
        assert_eq!(usage_event_params_from_ctx(&root), None);
    }

    #[test]
    fn usage_context_clone_shares_snapshot() {
        let original = UsageContext::new("acme");
        let cloned = original.clone();
        original.record(MeteringSnapshot {
            input_tokens: 3,
            output_tokens: 7,
            token_count: 10,
            model_name: Some("gpt".into()),
            agent_name: Some("bot".into()),
            provider_name: Some("openai".into()),
            success: true,
            counts_source: None,
            reason_code: None,
        });
        let snapshot = cloned.snapshot().expect("clone must share snapshot");
        assert_eq!(snapshot.token_count, 10);
        assert_eq!(snapshot.input_tokens, 3);
        assert_eq!(snapshot.output_tokens, 7);
    }

    #[test]
    fn usage_event_params_from_ctx_sees_record_on_clone() {
        let original = UsageContext::new("acme");
        let cloned = original.clone();
        let root = cordis::Context::new_root();
        let child = root.with_intercept(cloned);
        original.record(MeteringSnapshot {
            input_tokens: 4,
            output_tokens: 6,
            token_count: 10,
            model_name: Some("gpt".into()),
            agent_name: Some("bot".into()),
            provider_name: Some("openai".into()),
            success: true,
            counts_source: Some("estimated".to_string()),
            reason_code: None,
        });
        let params = usage_event_params_from_ctx(&child).expect("intercepted clone sees record");
        assert_eq!(params.tenant_id, "acme");
        assert_eq!(params.token_count, 10);
    }

    #[test]
    fn track_usage_records_only_from_shared_snapshot() {
        let usage = UsageContext::new("acme");
        assert!(usage.snapshot().is_none());
        usage.record(MeteringSnapshot {
            input_tokens: 1,
            output_tokens: 2,
            token_count: 3,
            model_name: None,
            agent_name: None,
            provider_name: None,
            success: true,
            counts_source: None,
            reason_code: None,
        });
        let clone = usage.clone();
        assert_eq!(clone.snapshot().map(|s| s.token_count), Some(3));
    }

    #[test]
    fn metering_success_only_completed_is_success() {
        use crate::api::handlers::v1::shared::metering_success;
        assert!(metering_success("completed"));
        assert!(!metering_success("failed"));
        assert!(!metering_success("error"));
        assert!(!metering_success("cancelled"));
        assert!(!metering_success(""));
    }

    #[test]
    fn parse_success_header_defaults_true_and_parses_false() {
        assert!(parse_success_header(&HeaderMap::new()));
        assert!(parse_success_header(&headers_with(&[(
            "x-success",
            "true"
        )])));
        assert!(!parse_success_header(&headers_with(&[(
            "x-success",
            "false"
        )])));
        assert!(!parse_success_header(&headers_with(&[("x-success", "0")])));
        assert!(!parse_success_header(&headers_with(&[(
            "x-success",
            "failed"
        )])));
    }

    #[test]
    fn parse_counts_source_header_accepts_known_vocabulary() {
        assert_eq!(
            parse_counts_source_header(&headers_with(&[("x-counts-source", "reported")])),
            Some("reported".to_string())
        );
        assert_eq!(
            parse_counts_source_header(&headers_with(&[("x-counts-source", "estimated")])),
            Some("estimated".to_string())
        );
        assert_eq!(
            parse_counts_source_header(&headers_with(&[("x-counts-source", "unknown")])),
            Some("unknown".to_string())
        );
        assert_eq!(parse_counts_source_header(&HeaderMap::new()), None);
        assert_eq!(
            parse_counts_source_header(&headers_with(&[("x-counts-source", "bogus")])),
            None
        );
    }

    #[test]
    fn has_metering_headers_true_for_success_and_source() {
        assert!(has_metering_headers(&headers_with(&[(
            "x-success",
            "false"
        )])));
        assert!(has_metering_headers(&headers_with(&[(
            "x-counts-source",
            "reported"
        )])));
    }

    #[test]
    fn parse_metering_headers_maps_failed_zeroed_snapshot() {
        let headers = headers_with(&[
            ("x-input-tokens", "0"),
            ("x-output-tokens", "0"),
            ("x-success", "false"),
            ("x-counts-source", "estimated"),
        ]);
        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert_eq!(snapshot.input_tokens, 0);
        assert_eq!(snapshot.output_tokens, 0);
        assert_eq!(snapshot.token_count, 0);
        assert!(!snapshot.success);
        assert_eq!(snapshot.counts_source.as_deref(), Some("estimated"));
        let params = usage_event_params("t-failed", &snapshot);
        assert!(!params.success);
        assert_eq!(params.token_count, 0);
    }

    #[test]
    fn parse_metering_headers_success_defaults_true_without_flag() {
        let headers = headers_with(&[("x-input-tokens", "5"), ("x-output-tokens", "7")]);
        let snapshot = parse_metering_headers(&headers).expect("snapshot");
        assert!(snapshot.success);
        assert_eq!(snapshot.counts_source, None);
    }

    /// Item 1.13: a failed run's class reaches the INSERT's params; the header
    /// fallback carries none.
    #[test]
    fn usage_event_params_carry_the_failure_class() {
        let snapshot = MeteringSnapshot {
            input_tokens: 0,
            output_tokens: 0,
            token_count: 0,
            model_name: Some("stub-model".to_string()),
            agent_name: Some("agent".to_string()),
            provider_name: Some("stub-provider".to_string()),
            success: false,
            counts_source: Some("estimated".to_string()),
            reason_code: Some("llm_error".to_string()),
        };
        let params = usage_event_params("t-failed", &snapshot);
        assert_eq!(params.reason_code.as_deref(), Some("llm_error"));
        assert!(!params.success);

        let from_headers =
            parse_metering_headers(&headers_with(&[("x-success", "false")])).expect("snapshot");
        assert_eq!(from_headers.reason_code, None);
    }
}
