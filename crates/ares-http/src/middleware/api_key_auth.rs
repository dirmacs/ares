#[cfg(test)]
use ares_agent::admit::quota_exceeded;
use ares_agent::admit::{AdmissionError, UsagePeriod, admit_with_details};
use ares_store::tenants::TenantDb;
use ares_types::models::QuotaExceeded;
#[cfg(test)]
use ares_types::models::TenantContext;
use axum::{
    Json,
    extract::Request,
    http::{HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use cordis::{Context, EventsService};
#[cfg(test)]
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiKeyAuthError {
    MissingAuthorizationHeader,
    InvalidAuthorizationHeader,
    InvalidAuthorizationFormat,
    InvalidApiKeyFormat,
}

impl ApiKeyAuthError {
    pub(crate) fn status_code(self) -> StatusCode {
        StatusCode::UNAUTHORIZED
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::MissingAuthorizationHeader => "Missing Authorization header",
            Self::InvalidAuthorizationHeader => "Invalid Authorization header",
            Self::InvalidAuthorizationFormat => {
                "Invalid Authorization format. Expected: Bearer ares_..."
            }
            Self::InvalidApiKeyFormat => "Invalid API key format. Must start with ares_",
        }
    }
}

// Test-only: only constructed in the auth-error round-trip tests below.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ErrorResponseBody {
    pub error: String,
}

pub(crate) fn parse_authorization_header(
    header: Option<&HeaderValue>,
) -> Result<&str, ApiKeyAuthError> {
    let auth_header = header.ok_or(ApiKeyAuthError::MissingAuthorizationHeader)?;
    auth_header
        .to_str()
        .map_err(|_| ApiKeyAuthError::InvalidAuthorizationHeader)
}

pub(crate) fn extract_api_key(auth_str: &str) -> Result<&str, ApiKeyAuthError> {
    auth_str
        .strip_prefix("Bearer ")
        .ok_or(ApiKeyAuthError::InvalidAuthorizationFormat)
}

pub(crate) fn validate_api_key_format(api_key: &str) -> Result<(), ApiKeyAuthError> {
    if api_key.starts_with("ares_") {
        Ok(())
    } else {
        Err(ApiKeyAuthError::InvalidApiKeyFormat)
    }
}

pub(crate) fn parse_bearer_api_key(auth_str: &str) -> Result<&str, ApiKeyAuthError> {
    let api_key = extract_api_key(auth_str)?;
    validate_api_key_format(api_key)?;
    Ok(api_key)
}

// Test-only: thin wrapper over ares_agent quota_exceeded; production calls the agent fn directly.
#[cfg(test)]
pub(crate) fn check_quota(
    tenant_ctx: &TenantContext,
    monthly_usage: u64,
    daily_usage: u64,
) -> Option<QuotaExceeded> {
    quota_exceeded(tenant_ctx, monthly_usage, daily_usage)
}

fn auth_error_response(err: ApiKeyAuthError) -> Response {
    error_response(err.status_code(), err.message())
}

fn quota_exceeded_response(exceeded: QuotaExceeded) -> Response {
    match exceeded {
        QuotaExceeded::Monthly => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Monthly request quota exceeded",
        ),
        QuotaExceeded::Daily => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "Daily rate limit exceeded")
        }
    }
}

pub async fn api_key_auth_middleware(req: Request, next: Next) -> Response {
    let auth_str = match parse_authorization_header(req.headers().get("authorization")) {
        Ok(s) => s,
        Err(e) => return auth_error_response(e),
    };

    let api_key = match parse_bearer_api_key(auth_str) {
        Ok(k) => k,
        Err(e) => return auth_error_response(e),
    };

    let extensions = req.extensions();
    let tenant_db: Arc<TenantDb> = match extensions.get::<Arc<TenantDb>>() {
        Some(db) => db.clone(),
        None => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Tenant database not configured",
            );
        }
    };

    let tenant_ctx = match tenant_db.verify_api_key(api_key).await {
        Ok(Some(ctx)) => ctx,
        Ok(None) => {
            return error_response(StatusCode::UNAUTHORIZED, "Invalid API key");
        }
        Err(e) => {
            tracing::error!("API key verification error: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to verify API key",
            );
        }
    };

    let base_ctx = req
        .extensions()
        .get::<Arc<Context>>()
        .cloned()
        .unwrap_or_else(Context::new_root);
    let admission_ctx = base_ctx.with_intercept(tenant_ctx.clone());
    if admission_ctx.get::<TenantDb>().is_none() {
        admission_ctx.provide_arc(tenant_db.clone());
    }
    if admission_ctx.get::<EventsService>().is_none() {
        admission_ctx.provide(EventsService::new());
    }

    if let Err(error) = admit_with_details(&admission_ctx).await {
        match error {
            AdmissionError::Quota(exceeded) => return quota_exceeded_response(exceeded),
            AdmissionError::Usage {
                period: UsagePeriod::Monthly,
                ..
            } => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Failed to check usage");
            }
            AdmissionError::Usage {
                period: UsagePeriod::Daily,
                ..
            } => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to check rate limit",
                );
            }
            AdmissionError::Event(_) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Failed to check usage");
            }
        }
    }

    // Least-privilege scopes: `full` bypasses, `ingest` may only call
    // `POST */v1/usage/events`. Checked after verify+admit per contract.
    if !tenant_ctx.allows_endpoint(req.method().as_str(), req.uri().path()) {
        return error_response(StatusCode::FORBIDDEN, "insufficient_scope");
    }

    let mut req = req;
    req.extensions_mut().insert(tenant_ctx);

    next.run(req).await
}

/// Pure scope gate for unit tests: `full` allows everything, `ingest`
/// allows only `POST */v1/usage/events`, `run` allows only `POST` agent
/// run routes plus the exact contract path `*/v1/assessment/next`.
/// Unknown scopes deny. One scope table: this builds a `TenantContext`
/// from its arguments and defers to `TenantContext::allows_endpoint`
/// rather than keeping a second, independently-maintained table (the
/// ruling's rejected option (c) — two sources of truth for authorisation).
// Test-only: scope-table probe; production authorises via TenantContext::allows_endpoint inline.
#[cfg(test)]
pub(crate) fn scope_allows(scopes: &str, method: &str, path: &str) -> bool {
    use ares_types::models::{TenantContext, TenantTier};
    TenantContext::with_key(
        String::new(),
        TenantTier::Free,
        String::new(),
        scopes.to_string(),
    )
    .allows_endpoint(method, path)
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = Json(serde_json::json!({
        "error": message
    }));
    (status, body).into_response()
}

pub use crate::auth::middleware::AuthUser;

#[cfg(test)]
mod tests {
    use super::*;
    use ares_types::models::{TenantContext, TenantTier};
    use axum::{
        Router,
        body::Body,
        extract::Extension,
        http::{HeaderValue, Request, StatusCode},
        middleware::Next,
        routing::get,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    static DB_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn response_error_message(response: axum::response::Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        json["error"].as_str().unwrap().to_string()
    }

    async fn protected_handler(Extension(ctx): Extension<TenantContext>) -> String {
        format!("protected:{}", ctx.tenant_id)
    }

    fn build_app(tenant_db: Arc<TenantDb>) -> Router {
        Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware))
            .layer(axum::middleware::from_fn(
                move |mut req: Request<Body>, next: Next| {
                    let db = tenant_db.clone();
                    async move {
                        req.extensions_mut().insert(db);
                        next.run(req).await
                    }
                },
            ))
    }

    fn build_app_with_context(tenant_db: Arc<TenantDb>, ctx: Arc<Context>) -> Router {
        Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware))
            .layer(axum::middleware::from_fn(
                move |mut req: Request<Body>, next: Next| {
                    let db = tenant_db.clone();
                    let ctx = ctx.clone();
                    async move {
                        req.extensions_mut().insert(db);
                        req.extensions_mut().insert(ctx);
                        next.run(req).await
                    }
                },
            ))
    }

    async fn provision_tenant(tenant_db: &TenantDb, name: &str) -> (String, String) {
        let tenant = tenant_db
            .create_tenant(name.to_string(), TenantTier::Free)
            .await
            .expect("create tenant");
        let (_, api_key) = tenant_db
            .create_api_key(&tenant.id, format!("{name}-key"), None, None)
            .await
            .expect("create api key");
        (tenant.id, api_key)
    }

    // --- pure helper unit tests (no DB / HTTP) ---

    #[test]
    fn test_parse_authorization_header_missing() {
        assert_eq!(
            parse_authorization_header(None),
            Err(ApiKeyAuthError::MissingAuthorizationHeader)
        );
    }

    #[test]
    fn test_parse_authorization_header_valid() {
        let header = HeaderValue::from_static("Bearer ares_test");
        assert_eq!(
            parse_authorization_header(Some(&header)),
            Ok("Bearer ares_test")
        );
    }

    #[test]
    fn test_parse_authorization_header_invalid_bytes() {
        let header = HeaderValue::from_bytes(b"Bearer \xFF\xFE").unwrap();
        assert_eq!(
            parse_authorization_header(Some(&header)),
            Err(ApiKeyAuthError::InvalidAuthorizationHeader)
        );
    }

    #[test]
    fn test_parse_authorization_header_basic_auth_value() {
        let header = HeaderValue::from_static("Basic dXNlcjpwYXNz");
        assert_eq!(
            parse_authorization_header(Some(&header)),
            Ok("Basic dXNlcjpwYXNz")
        );
    }

    #[test]
    fn test_extract_api_key_strips_bearer_prefix() {
        assert_eq!(extract_api_key("Bearer ares_abc123"), Ok("ares_abc123"));
    }

    #[test]
    fn test_extract_api_key_rejects_basic_auth() {
        assert_eq!(
            extract_api_key("Basic abc123"),
            Err(ApiKeyAuthError::InvalidAuthorizationFormat)
        );
    }

    #[test]
    fn test_extract_api_key_rejects_lowercase_bearer() {
        assert_eq!(
            extract_api_key("bearer ares_abc"),
            Err(ApiKeyAuthError::InvalidAuthorizationFormat)
        );
    }

    #[test]
    fn test_extract_api_key_rejects_missing_space() {
        assert_eq!(
            extract_api_key("Bearerares_abc"),
            Err(ApiKeyAuthError::InvalidAuthorizationFormat)
        );
    }

    #[test]
    fn test_extract_api_key_accepts_empty_token() {
        assert_eq!(extract_api_key("Bearer "), Ok(""));
    }

    #[test]
    fn test_extract_api_key_rejects_token_without_bearer() {
        assert_eq!(
            extract_api_key("ares_abc123"),
            Err(ApiKeyAuthError::InvalidAuthorizationFormat)
        );
    }

    #[test]
    fn test_extract_api_key_preserves_trailing_segments() {
        assert_eq!(
            extract_api_key("Bearer ares_key extra"),
            Ok("ares_key extra")
        );
    }

    #[test]
    fn test_validate_api_key_format_accepts_ares_prefix() {
        assert!(validate_api_key_format("ares_live_abc123").is_ok());
    }

    #[test]
    fn test_validate_api_key_format_accepts_ares_only() {
        assert!(validate_api_key_format("ares_").is_ok());
    }

    #[test]
    fn test_validate_api_key_format_rejects_missing_prefix() {
        assert_eq!(
            validate_api_key_format("abc123"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_validate_api_key_format_rejects_wrong_prefix() {
        assert_eq!(
            validate_api_key_format("openai_sk_test"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_validate_api_key_format_rejects_ares_without_underscore() {
        assert_eq!(
            validate_api_key_format("aresabc"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_validate_api_key_format_rejects_uppercase_ares() {
        assert_eq!(
            validate_api_key_format("ARES_abc"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_validate_api_key_format_rejects_empty() {
        assert_eq!(
            validate_api_key_format(""),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn scope_allows_full_bypasses_and_ingest_restricts_to_ingest() {
        assert!(scope_allows("full", "POST", "/v1/agents/x/run"));
        assert!(scope_allows("full", "GET", "/v1/usage"));
        assert!(!scope_allows("ingest", "POST", "/v1/agents/x/run"));
        assert!(!scope_allows("ingest", "GET", "/v1/usage/events"));
        assert!(scope_allows("ingest", "POST", "/v1/usage/events"));
        assert!(scope_allows("ingest", "POST", "/api/v1/usage/events"));
        assert!(scope_allows("ingest", "POST", "/usage/events"));
        assert!(!scope_allows("ingest", "GET", "/usage/events"));
        assert!(scope_allows("run", "POST", "/v1/agents/x/run"));
        assert!(scope_allows("run", "POST", "/agents/x/run"));
        assert!(!scope_allows("run", "GET", "/v1/agents/x/run"));
        assert!(!scope_allows("run", "POST", "/v1/api-keys"));
        assert!(!scope_allows("run", "POST", "/v1/api-keys/k/rotate"));
        assert!(!scope_allows("run", "DELETE", "/v1/api-keys/k"));
        assert!(!scope_allows("run", "DELETE", "/v1/tenant/data"));
        assert!(!scope_allows("run", "POST", "/v1/usage/events"));
        // Unknown scopes fail closed at the gate.
        assert!(!scope_allows("weird", "POST", "/v1/agents/x/run"));
        assert!(!scope_allows("weird", "GET", "/health"));
    }

    #[test]
    fn scope_allows_agrees_with_tenant_context() {
        let scopes = ["full", "ingest", "run", "banana", ""];
        let methods = ["GET", "POST", "DELETE"];
        let paths = [
            "/v1/assessment/next",
            "/api/v1/assessment/next",
            "/assessment/next",
            "/v1/assessment",
            "/v1/assessment/",
            "/v1/assessment/next/",
            "/v1/assessment/next/x",
            "/v1/assessment/nextx",
            "/v1/assessment/next2",
            "/v1/assessment/other",
            "/v1/assessmentnext",
            "/next",
            "/v1/next",
            "/v1/recommend/rank",
            "/v1/insights/phrase",
            "/v1/journaling/prompt",
            "/v1/nav/turn",
            "/v1/chat",
            "/v1/agents/x/run",
            "/v1/usage/events",
        ];
        for scope in scopes {
            let ctx =
                TenantContext::with_key("t".into(), TenantTier::Free, "k".into(), scope.into());
            for method in methods {
                for path in paths {
                    assert_eq!(
                        scope_allows(scope, method, path),
                        ctx.allows_endpoint(method, path),
                        "scope={scope:?} method={method} path={path} disagree"
                    );
                }
            }
        }
    }

    #[test]
    fn test_validate_api_key_format_rejects_leading_whitespace() {
        assert_eq!(
            validate_api_key_format(" ares_abc"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_validate_api_key_format_rejects_embedded_ares_prefix() {
        assert_eq!(
            validate_api_key_format("prefix_ares_abc"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_parse_bearer_api_key_success() {
        assert_eq!(
            parse_bearer_api_key("Bearer ares_valid_key"),
            Ok("ares_valid_key")
        );
    }

    #[test]
    fn test_parse_bearer_api_key_fails_on_bad_format() {
        assert_eq!(
            parse_bearer_api_key("Token ares_valid_key"),
            Err(ApiKeyAuthError::InvalidAuthorizationFormat)
        );
    }

    #[test]
    fn test_parse_bearer_api_key_fails_on_bad_prefix() {
        assert_eq!(
            parse_bearer_api_key("Bearer sk_test_key"),
            Err(ApiKeyAuthError::InvalidApiKeyFormat)
        );
    }

    #[test]
    fn test_check_quota_none_under_limits() {
        let ctx = TenantContext::new("t1".into(), TenantTier::Free);
        assert_eq!(check_quota(&ctx, 0, 0), None);
        assert_eq!(check_quota(&ctx, 999, 49), None);
    }

    #[test]
    fn test_check_quota_monthly_at_boundary() {
        let ctx = TenantContext::new("t1".into(), TenantTier::Free);
        assert_eq!(check_quota(&ctx, 1_000, 0), Some(QuotaExceeded::Monthly));
    }

    #[test]
    fn test_check_quota_daily_at_boundary() {
        let ctx = TenantContext::new("t1".into(), TenantTier::Free);
        assert_eq!(check_quota(&ctx, 0, 50), Some(QuotaExceeded::Daily));
    }

    #[test]
    fn test_check_quota_monthly_takes_precedence() {
        let ctx = TenantContext::new("t1".into(), TenantTier::Free);
        assert_eq!(check_quota(&ctx, 1_000, 50), Some(QuotaExceeded::Monthly));
    }

    #[test]
    fn test_check_quota_dev_tier_daily_boundary() {
        let ctx = TenantContext::new("dev".into(), TenantTier::Dev);
        assert_eq!(check_quota(&ctx, 0, 1_999), None);
        assert_eq!(check_quota(&ctx, 0, 2_000), Some(QuotaExceeded::Daily));
    }

    #[test]
    fn test_check_quota_enterprise_allows_large_usage() {
        let ctx = TenantContext::new("ent".into(), TenantTier::Enterprise);
        assert_eq!(check_quota(&ctx, 1_000_000, 1_000_000), None);
    }

    #[test]
    fn test_api_key_auth_error_messages() {
        assert_eq!(
            ApiKeyAuthError::MissingAuthorizationHeader.message(),
            "Missing Authorization header"
        );
        assert_eq!(
            ApiKeyAuthError::InvalidAuthorizationHeader.message(),
            "Invalid Authorization header"
        );
        assert_eq!(
            ApiKeyAuthError::InvalidAuthorizationFormat.message(),
            "Invalid Authorization format. Expected: Bearer ares_..."
        );
        assert_eq!(
            ApiKeyAuthError::InvalidApiKeyFormat.message(),
            "Invalid API key format. Must start with ares_"
        );
    }

    #[test]
    fn test_api_key_auth_error_status_codes() {
        assert_eq!(
            ApiKeyAuthError::MissingAuthorizationHeader.status_code(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ApiKeyAuthError::InvalidApiKeyFormat.status_code(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn test_error_response_body_serde_roundtrip() {
        let body = ErrorResponseBody {
            error: "quota exceeded".to_string(),
        };
        let json = serde_json::to_string(&body).unwrap();
        let decoded: ErrorResponseBody = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, body);
    }

    #[test]
    fn test_error_response_body_deserialize_from_json() {
        let decoded: ErrorResponseBody =
            serde_json::from_str(r#"{"error":"Invalid API key"}"#).unwrap();
        assert_eq!(decoded.error, "Invalid API key");
    }

    #[test]
    fn test_error_response_body_serialize_shape() {
        let body = ErrorResponseBody {
            error: "test".to_string(),
        };
        let value: serde_json::Value = serde_json::to_value(body).unwrap();
        assert_eq!(value["error"], "test");
    }

    #[tokio::test]
    async fn test_auth_error_response_missing_header() {
        let response = auth_error_response(ApiKeyAuthError::MissingAuthorizationHeader);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_error_message(response).await,
            "Missing Authorization header"
        );
    }

    #[tokio::test]
    async fn test_quota_exceeded_response_monthly() {
        let response = quota_exceeded_response(QuotaExceeded::Monthly);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_error_message(response).await,
            "Monthly request quota exceeded"
        );
    }

    #[tokio::test]
    async fn test_quota_exceeded_response_daily() {
        let response = quota_exceeded_response(QuotaExceeded::Daily);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_error_message(response).await,
            "Daily rate limit exceeded"
        );
    }

    // --- integration middleware tests (existing, extended where noted) ---

    #[tokio::test]
    async fn test_middleware_no_auth_header() {
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_error_message(response).await,
            "Missing Authorization header"
        );
    }

    #[tokio::test]
    async fn test_middleware_invalid_format() {
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Basic abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_error_message(response).await,
            "Invalid Authorization format. Expected: Bearer ares_..."
        );
    }

    #[tokio::test]
    async fn test_middleware_missing_prefix() {
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_error_message(response).await,
            "Invalid API key format. Must start with ares_"
        );
    }

    #[tokio::test]
    async fn test_middleware_missing_tenant_db() {
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(axum::middleware::from_fn(api_key_auth_middleware));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer ares_test_key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response_error_message(response).await,
            "Tenant database not configured"
        );
    }

    #[tokio::test]
    async fn test_middleware_valid_api_key_passes() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db));
        let (tenant_id, api_key) = provision_tenant(&tenant_db, "auth-pass").await;
        let app = build_app(tenant_db);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, format!("protected:{tenant_id}"));
    }
    #[tokio::test]
    async fn test_middleware_invalid_api_key_rejected() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db));
        let (_tenant_id, _api_key) = provision_tenant(&tenant_db, "auth-invalid").await;
        let app = build_app(tenant_db);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer ares_invalid_key_value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response_error_message(response).await, "Invalid API key");
    }
    #[tokio::test]
    async fn test_middleware_monthly_quota_exceeded() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-monthly").await;

        for _ in 0..1_000 {
            tenant_db
                .record_usage_event(&_tenant_id, 1, 0, true, None)
                .await
                .expect("record usage");
        }

        let app = build_app(tenant_db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_error_message(response).await,
            "Monthly request quota exceeded"
        );
    }
    #[tokio::test]
    async fn test_middleware_event_denial_maps_to_quota_response() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-event-deny").await;
        let ctx = Context::new_root();
        let events = ctx.provide(cordis::EventsService::new());
        events.on("agent.admit".into(), |_payload| async {
            Ok::<_, cordis::CordisError>(serde_json::json!({ "deny": "monthly" }))
        });
        let app = build_app_with_context(tenant_db, ctx);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_error_message(response).await,
            "Monthly request quota exceeded"
        );
    }

    #[tokio::test]
    async fn test_middleware_daily_quota_exceeded() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-daily").await;

        for _ in 0..50 {
            tenant_db
                .record_usage_event(&_tenant_id, 1, 0, true, None)
                .await
                .expect("record usage");
        }

        let app = build_app(tenant_db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_error_message(response).await,
            "Daily rate limit exceeded"
        );
    }
    /// A handler that meters exactly like a real run: the production
    /// `usage_response` emitter, so `track_usage`'s header fallback is the
    /// one under test (not a hand-rolled header set).
    async fn metered_handler() -> Response {
        crate::api::handlers::v1::shared::usage_response(
            serde_json::json!({"status": "completed"}),
            3,
            4,
            "test-model",
            "test-provider",
            "test-agent",
            true,
            "reported",
        )
    }

    /// The same metered response after a pause: the measured duration must cover it.
    async fn slow_metered_handler() -> Response {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        metered_handler().await
    }

    /// Production layer order: db injection (outermost) → API-key auth →
    /// `track_usage` (innermost, so it observes the `TenantContext` that auth
    /// inserts and the metered response on the way out).
    fn build_metered_app(tenant_db: Arc<TenantDb>) -> Router {
        Router::new()
            .route("/protected", get(metered_handler))
            .route("/slow", get(slow_metered_handler))
            .layer(axum::middleware::from_fn(
                crate::middleware::usage::track_usage,
            ))
            .layer(axum::middleware::from_fn(api_key_auth_middleware))
            .layer(axum::middleware::from_fn(
                move |mut req: Request<Body>, next: Next| {
                    let db = tenant_db.clone();
                    async move {
                        req.extensions_mut().insert(db);
                        next.run(req).await
                    }
                },
            ))
    }

    /// Authoritative counter read, bypassing the in-memory read cache that
    /// `get_daily_requests` consults.
    async fn stored_requests(pool: &sqlx::PgPool, tenant_id: &str, table: &str) -> i64 {
        // `::bigint` mirrors the production SUM cast in `get_daily_requests`;
        // a bare SUM over an integer column decodes as NUMERIC.
        let sql = format!(
            "SELECT COALESCE(SUM(request_count), 0)::bigint FROM {table} WHERE tenant_id = $1"
        );
        sqlx::query_scalar(&sql)
            .bind(tenant_id)
            .fetch_one(pool)
            .await
            .expect("read counter")
    }

    async fn usage_event_count(pool: &sqlx::PgPool, tenant_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_events WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_one(pool)
            .await
            .expect("count usage events")
    }

    /// `track_usage` records asynchronously (`tokio::spawn`), so a single
    /// yield is not enough; poll the table until it settles or the budget
    /// runs out.
    async fn wait_for_request_count(pool: &sqlx::PgPool, tenant_id: &str, expected: i64) -> i64 {
        for _ in 0..200 {
            let actual = stored_requests(pool, tenant_id, "daily_rate_limits").await;
            if actual == expected {
                return actual;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        stored_requests(pool, tenant_id, "daily_rate_limits").await
    }

    /// One metered request, then the tenant's one `usage_events` row, as
    /// `(model_name, provider_name, agent_name, success, duration_ms, api_key_id)`.
    async fn metered_row(
        pool: &sqlx::PgPool,
        tenant_id: &str,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        i64,
        Option<String>,
    ) {
        for _ in 0..200 {
            let rows: Vec<(
                Option<String>,
                Option<String>,
                Option<String>,
                bool,
                i64,
                Option<String>,
            )> = sqlx::query_as(
                "SELECT model_name, provider_name, agent_name, success, duration_ms, api_key_id \
                 FROM usage_events WHERE tenant_id = $1",
            )
            .bind(tenant_id)
            .fetch_all(pool)
            .await
            .expect("read usage row");
            if let Some(row) = rows.into_iter().next() {
                return row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("no usage_events row for the metered request");
    }

    /// The per-call meter: a request writes a row naming the real model, provider
    /// and agent, the key that made it, and how long it took. A duration of 0 is
    /// what the column held on every HTTP row before this was measured.
    #[tokio::test]
    async fn test_metered_request_records_duration_model_and_key() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (tenant_id, api_key) = provision_tenant(&tenant_db, "meter-duration").await;
        let app = build_metered_app(tenant_db);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/slow")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (model, provider, agent, success, duration_ms, key_id) =
            metered_row(&db.pool, &tenant_id).await;
        assert_eq!(model.as_deref(), Some("test-model"));
        assert_eq!(provider.as_deref(), Some("test-provider"));
        assert_eq!(agent.as_deref(), Some("test-agent"));
        assert!(success);
        assert!(
            duration_ms >= 80,
            "the row must carry the request's measured time (handler slept 80 ms), got {duration_ms}"
        );
        assert!(
            key_id.is_some(),
            "the row names the API key that made the call"
        );
    }

    /// A fast request is never recorded as 0: the duration rounds up to a whole
    /// millisecond, so 0 keeps meaning "not measured".
    #[tokio::test]
    async fn test_fast_metered_request_duration_is_never_zero() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (tenant_id, api_key) = provision_tenant(&tenant_db, "meter-fast").await;
        let app = build_metered_app(tenant_db);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (_, _, _, _, duration_ms, _) = metered_row(&db.pool, &tenant_id).await;
        assert!(duration_ms >= 1, "got {duration_ms}");
    }

    #[test]
    fn elapsed_ms_rounds_up_and_never_reports_a_measured_request_as_zero() {
        use crate::middleware::usage::elapsed_ms;
        use std::time::Duration;
        assert_eq!(elapsed_ms(Duration::from_nanos(1)), 1);
        assert_eq!(elapsed_ms(Duration::from_micros(999)), 1);
        assert_eq!(elapsed_ms(Duration::from_micros(1000)), 1);
        assert_eq!(elapsed_ms(Duration::from_micros(1001)), 2);
        assert_eq!(elapsed_ms(Duration::from_millis(250)), 250);
        assert_eq!(elapsed_ms(Duration::ZERO), 0);
    }

    /// Regression (ares#96): real requests must move the quota counters the
    /// admission gate reads. Pre-fix this is 0 and the assertion fails.
    #[tokio::test]
    async fn test_metered_requests_increment_quota_counters() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (tenant_id, api_key) = provision_tenant(&tenant_db, "meter-counters").await;
        let app = build_metered_app(tenant_db);

        const N: i64 = 5;
        for _ in 0..N {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/protected")
                        .header("Authorization", format!("Bearer {api_key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let daily = wait_for_request_count(&db.pool, &tenant_id, N).await;
        assert_eq!(
            daily, N,
            "each metered request must count exactly once toward the daily limit"
        );

        // Exactly N, not 2N: the counter write must not be duplicated
        // alongside the `usage_events` insert.
        let monthly = stored_requests(&db.pool, &tenant_id, "monthly_usage_cache").await;
        assert_eq!(monthly, N, "monthly counter must match the daily one");
        assert_eq!(
            usage_event_count(&db.pool, &tenant_id).await,
            N,
            "one usage_events row per request"
        );

        // Tokens flow too: each response carried 3 + 4.
        let tokens: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(token_count), 0)::bigint FROM monthly_usage_cache WHERE tenant_id = $1",
        )
        .bind(&tenant_id)
        .fetch_one(&db.pool)
        .await
        .expect("read token counter");
        assert_eq!(tokens, N * 7, "monthly token counter must accumulate");
    }

    /// End-to-end (ares#96): once the Free daily limit is reached by real
    /// traffic, the gate denies with 429. Pre-fix the counters never move,
    /// so the 51st request is still served.
    #[tokio::test]
    async fn test_real_traffic_eventually_trips_daily_rate_limit() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (tenant_id, api_key) = provision_tenant(&tenant_db, "meter-daily").await;
        let app = build_metered_app(tenant_db);

        // Free tier allows 50 requests/day.
        const FREE_DAILY: i64 = 50;
        let mut statuses = Vec::new();
        for _ in 0..FREE_DAILY {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/protected")
                        .header("Authorization", format!("Bearer {api_key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            statuses.push(response.status().as_u16());
        }
        assert!(
            statuses.iter().all(|s| *s == 200),
            "the first {FREE_DAILY} requests are within quota: {statuses:?}"
        );

        wait_for_request_count(&db.pool, &tenant_id, FREE_DAILY).await;

        // The next request must be refused by the gate.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "quota must deny once daily_rate_limits reaches the Free limit"
        );
        assert_eq!(
            response_error_message(response).await,
            "Daily rate limit exceeded"
        );
    }
    #[tokio::test]
    async fn test_middleware_invalid_auth_header_bytes() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let app = build_app(tenant_db);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header(
                        axum::http::header::AUTHORIZATION,
                        axum::http::HeaderValue::from_bytes(b"Bearer \xFF\xFE").unwrap(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_error_message(response).await,
            "Invalid Authorization header"
        );
    }
    #[tokio::test]
    async fn test_middleware_verify_api_key_db_error() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-db-verify").await;

        sqlx::query("ALTER TABLE api_keys RENAME TO api_keys_hidden")
            .execute(&db.pool)
            .await
            .expect("hide api_keys");

        let app = build_app(tenant_db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response_error_message(response).await,
            "Failed to verify API key"
        );
        sqlx::query("ALTER TABLE api_keys_hidden RENAME TO api_keys")
            .execute(&db.pool)
            .await
            .expect("restore api_keys");
    }
    #[tokio::test]
    async fn test_middleware_monthly_usage_db_error() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-db-monthly").await;

        sqlx::query("ALTER TABLE monthly_usage_cache RENAME TO monthly_usage_cache_hidden")
            .execute(&db.pool)
            .await
            .expect("hide monthly_usage_cache");

        let app = build_app(tenant_db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response_error_message(response).await,
            "Failed to check usage"
        );
        sqlx::query("ALTER TABLE monthly_usage_cache_hidden RENAME TO monthly_usage_cache")
            .execute(&db.pool)
            .await
            .expect("restore monthly_usage_cache");
    }
    #[tokio::test]
    async fn test_middleware_daily_usage_db_error() {
        let _db_guard = DB_TEST_LOCK.lock().await;

        let db = Arc::new(ares_test_support::client().await);
        let tenant_db = Arc::new(TenantDb::new(db.clone()));
        let (_tenant_id, api_key) = provision_tenant(&tenant_db, "auth-db-daily").await;

        sqlx::query("ALTER TABLE daily_rate_limits RENAME TO daily_rate_limits_hidden")
            .execute(&db.pool)
            .await
            .expect("hide daily_rate_limits");

        let app = build_app(tenant_db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {api_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response_error_message(response).await,
            "Failed to check rate limit"
        );
        sqlx::query("ALTER TABLE daily_rate_limits_hidden RENAME TO daily_rate_limits")
            .execute(&db.pool)
            .await
            .expect("restore daily_rate_limits");
    }
    #[tokio::test]
    async fn test_error_response_json_body() {
        let response = error_response(StatusCode::UNAUTHORIZED, "test message");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "test message");

        let decoded: ErrorResponseBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(decoded.error, "test message");
    }

    #[tokio::test]
    async fn test_error_response_internal_server_error_body() {
        let response = error_response(StatusCode::INTERNAL_SERVER_ERROR, "db unavailable");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response_error_message(response).await, "db unavailable");
    }
}
