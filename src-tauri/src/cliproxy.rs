//! CLIProxyAPI v0 management compatibility (`/v0/management/*`).
//!
//! Lets clients that expect a CLIProxyAPI hub (e.g. T3 Code's "Add a
//! CLIProxyAPI hub" dialog, which speaks to `CliproxyApi` in its server)
//! point straight at Proxy Dock instead of running a separate
//! CLIProxyAPI server. The management key is the unified gateway key
//! (checked by `gate_middleware` via [`management_authorized`]); this
//! module only serves the four endpoints T3's client calls:
//!
//! - `GET  /v0/management/auth-files` — accounts as auth files
//! - `GET  /v0/management/auth-files/models` — cached catalog per account
//! - `POST /v0/management/api-call` — quota/profile proxy with a strict
//!   SSRF allowlist and `$TOKEN$` substitution
//! - `POST /v0/management/reset-quota` — existence-validated no-op
//!
//! Secrets never leave the process: auth-files entries carry no token
//! material, `/api-call` substitutes the stored token into upstream
//! headers only, and error bodies never include credential values.

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};

use crate::gateway::router::AppState;

/// Upstream response body cap for `/api-call` (same 1 MiB limit as T3).
const MAX_UPSTREAM_BODY: usize = 1024 * 1024;
/// Header names dropped from caller-supplied `/api-call` headers:
/// hop-by-hop or request-framing headers never forward upstream.
const REQUEST_DROP_HEADERS: [&str; 4] =
    ["host", "content-length", "connection", "transfer-encoding"];
/// Header names never returned to the caller in `/api-call` responses.
const RESPONSE_DROP_HEADERS: [&str; 3] = ["authorization", "set-cookie", "cookie"];

// ---------------------------------------------------------------------------
// Path / auth helpers (exported for `gate_middleware`)
// ---------------------------------------------------------------------------

/// `true` iff `path` is the management prefix itself or under it.
pub fn is_management_path(path: &str) -> bool {
    path == "/v0/management" || path.starts_with("/v0/management/")
}

/// Authorize a management request against the expected gateway key.
///
/// Accepts `Authorization: Bearer <key>` (case-insensitive scheme,
/// RFC 9110) or `X-Management-Key: <key>`, compared with
/// [`crate::gateway_key::timing_safe_eq`]. Fails closed: a missing/empty
/// `expected` never authorizes.
pub fn management_authorized(
    headers: &HeaderMap,
    expected: Option<&str>,
) -> Result<(), &'static str> {
    let Some(want) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("invalid management key");
    };
    let mut present_any = false;

    // X-Management-Key: <key>
    if let Some(raw) = headers.get("x-management-key") {
        present_any = true;
        if let Ok(value) = raw.to_str() {
            let presented = value.trim();
            if is_well_formed_token(presented)
                && crate::gateway_key::timing_safe_eq(presented, want)
            {
                return Ok(());
            }
        }
    }

    // Authorization: Bearer <key> (scheme is case-insensitive).
    if let Some(raw) = headers.get(axum::http::header::AUTHORIZATION) {
        present_any = true;
        if let Ok(value) = raw.to_str() {
            // `get(..7)` (not slicing) so a multi-byte prefix can't panic.
            if value.len() > 7
                && value
                    .get(..7)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            {
                let presented = value[7..].trim();
                if is_well_formed_token(presented)
                    && crate::gateway_key::timing_safe_eq(presented, want)
                {
                    return Ok(());
                }
            }
        }
    }

    if present_any {
        Err("invalid management key")
    } else {
        Err("missing management key")
    }
}

/// A presented token is well-formed when non-empty with no whitespace or
/// control characters (interior whitespace means a malformed header, not
/// a key that happens to contain a space).
fn is_well_formed_token(token: &str) -> bool {
    !token.is_empty()
        && !token
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// HTTP 401 with the CLIProxyAPI error shape: `{"error": msg}`.
pub fn unauthorized_response(msg: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

// ---------------------------------------------------------------------------
// Provider mapping + auth_index (de)serialization
// ---------------------------------------------------------------------------

/// CLIProxyAPI provider name for a Proxy Dock slug.
pub(crate) fn provider_name_for(slug: &str) -> Option<&'static str> {
    match slug {
        "chatgpt" => Some("codex"),
        "claude" => Some("claude"),
        "antigravity" => Some("antigravity"),
        "commandcode" => Some("commandcode"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

/// `"{slug}:{account_id}"` — the auth-file `id` / `auth_index`.
pub(crate) fn format_auth_index(slug: &str, account_id: &str) -> String {
    format!("{slug}:{account_id}")
}

/// Inverse of [`format_auth_index`]: splits on the *first* `:` so a `:`
/// inside `account_id` (e.g. an email-shaped or key-derived id) survives
/// the round trip. The slug must be a known provider slug.
pub(crate) fn parse_auth_index(auth_index: &str) -> Option<(String, String)> {
    let (slug, account_id) = auth_index.split_once(':')?;
    if !crate::PROVIDER_SLUGS.contains(&slug) || account_id.is_empty() {
        return None;
    }
    Some((slug.to_string(), account_id.to_string()))
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v0/management/auth-files", get(list_auth_files))
        .route(
            "/v0/management/auth-files/models",
            get(list_auth_file_models),
        )
        .route("/v0/management/api-call", post(api_call))
        .route("/v0/management/reset-quota", post(reset_quota))
}

// ---------------------------------------------------------------------------
// GET /v0/management/auth-files
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct AuthFileIdToken {
    #[serde(skip_serializing_if = "Option::is_none")]
    chatgpt_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chatgpt_plan_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_type: Option<String>,
}

#[derive(Debug, Serialize)]
struct AuthFile {
    id: String,
    auth_index: String,
    provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<AuthFileIdToken>,
}

#[derive(Debug, Serialize)]
struct AuthFilesResponse {
    files: Vec<AuthFile>,
}

/// Account rows for the auth-files listing:
/// `(provider_slug, id, plan, enabled, verified)`.
type AuthFileRow = (String, String, Option<String>, i64, i64);

async fn list_auth_files(State(state): State<AppState>) -> Response {
    // Canonical rolling order (policy priority, then account priority, then
    // id) — same join/order as `candidate_accounts`, minus its slug/enabled
    // filters: disabled and unverified accounts still list (flagged
    // `disabled: true`) so the hub UI can show them greyed out.
    const WITH_VERIFIED: &str = "SELECT a.provider_slug, a.id, a.plan, COALESCE(r.enabled, 1), COALESCE(a.verified, 1) \
        FROM accounts a LEFT JOIN routing_policy r ON r.provider_slug = a.provider_slug AND r.account_id = a.id \
        ORDER BY a.provider_slug, COALESCE(r.priority, a.priority, 1), a.id";
    // Pre-011 DBs have no `a.verified` column: fall back to treating every
    // account as verified (same pattern as `candidate_accounts`).
    const WITHOUT_VERIFIED: &str = "SELECT a.provider_slug, a.id, a.plan, COALESCE(r.enabled, 1), 1 \
        FROM accounts a LEFT JOIN routing_policy r ON r.provider_slug = a.provider_slug AND r.account_id = a.id \
        ORDER BY a.provider_slug, COALESCE(r.priority, a.priority, 1), a.id";

    let rows: Vec<AuthFileRow> = match sqlx::query_as::<_, AuthFileRow>(WITH_VERIFIED)
        .fetch_all(&state.pool)
        .await
    {
        Ok(rows) => rows,
        Err(_) => match sqlx::query_as::<_, AuthFileRow>(WITHOUT_VERIFIED)
            .fetch_all(&state.pool)
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to list auth files",
                )
            }
        },
    };

    let mut files = Vec::with_capacity(rows.len());
    for (slug, account_id, plan, enabled, verified) in rows {
        // Off-thread vault read; the secret itself never leaves this fn.
        let secret = crate::secrets::read_raw_token_async(slug.clone(), account_id.clone())
            .await
            .unwrap_or_default();
        let token_bad =
            secret.trim().is_empty() || crate::adapters::commandcode::is_placeholder_token(&secret);
        let mut disabled = token_bad || enabled == 0 || verified == 0;

        let (email, id_token) = if matches!(slug.as_str(), "chatgpt" | "claude") {
            match serde_json::from_str::<crate::oauth::StoredCredential>(secret.trim()) {
                Ok(cred) => {
                    // A wrapped placeholder access token is still no credential.
                    if crate::adapters::commandcode::is_placeholder_token(&cred.access_token) {
                        disabled = true;
                    }
                    let email = cred.email.trim().to_string();
                    let email = if email.is_empty() { None } else { Some(email) };
                    let id_token = if slug == "chatgpt" {
                        let account = cred.account_id.trim().to_string();
                        let plan = plan.as_deref().unwrap_or("").trim().to_string();
                        let token = AuthFileIdToken {
                            chatgpt_account_id: if account.is_empty() {
                                None
                            } else {
                                Some(account)
                            },
                            chatgpt_plan_type: if plan.is_empty() {
                                None
                            } else {
                                Some(plan.clone())
                            },
                            plan_type: if plan.is_empty() { None } else { Some(plan) },
                        };
                        if token.chatgpt_account_id.is_none()
                            && token.chatgpt_plan_type.is_none()
                            && token.plan_type.is_none()
                        {
                            None
                        } else {
                            Some(token)
                        }
                    } else {
                        None
                    };
                    (email, id_token)
                }
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };

        let auth_index = format_auth_index(&slug, &account_id);
        files.push(AuthFile {
            id: auth_index.clone(),
            auth_index,
            provider: provider_name_for(&slug)
                .map(str::to_string)
                .unwrap_or_else(|| slug.clone()),
            email,
            disabled,
            id_token,
        });
    }

    Json(AuthFilesResponse { files }).into_response()
}

// ---------------------------------------------------------------------------
// GET /v0/management/auth-files/models?name=<id>
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AuthFileModelsQuery {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct ModelId {
    id: String,
}

#[derive(Debug, Serialize)]
struct AuthFileModelsResponse {
    models: Vec<ModelId>,
}

async fn account_exists(pool: &sqlx::SqlitePool, slug: &str, account_id: &str) -> bool {
    sqlx::query_as::<_, (i64,)>("SELECT 1 FROM accounts WHERE provider_slug = ? AND id = ?")
        .bind(slug)
        .bind(account_id)
        .fetch_optional(pool)
        .await
        .unwrap_or(None)
        .is_some()
}

async fn list_auth_file_models(
    State(state): State<AppState>,
    Query(query): Query<AuthFileModelsQuery>,
) -> Response {
    let Some(name) = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_response(StatusCode::BAD_REQUEST, "missing name");
    };
    let Some((slug, _account_id)) = parse_auth_index(name) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid auth file name");
    };
    if !account_exists(&state.pool, &slug, &_account_id).await {
        return error_response(StatusCode::NOT_FOUND, "unknown auth_index");
    }
    let (entries, _updated_at, _stale) = crate::catalog::read_cache(&state.pool, &slug).await;
    let models = entries
        .into_iter()
        .map(|e| ModelId { id: e.native_id })
        .collect();
    Json(AuthFileModelsResponse { models }).into_response()
}

// ---------------------------------------------------------------------------
// POST /v0/management/reset-quota
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ResetQuotaRequest {
    auth_index: String,
}

#[derive(Debug, Serialize)]
struct ResetQuotaResponse {
    status: String,
    auth_index: String,
    models: Vec<ModelId>,
}

async fn reset_quota(
    State(state): State<AppState>,
    Json(req): Json<ResetQuotaRequest>,
) -> Response {
    let Some((slug, account_id)) = parse_auth_index(&req.auth_index) else {
        return error_response(StatusCode::NOT_FOUND, "unknown auth_index");
    };
    if !account_exists(&state.pool, &slug, &account_id).await {
        return error_response(StatusCode::NOT_FOUND, "unknown auth_index");
    }
    Json(ResetQuotaResponse {
        status: "ok".to_string(),
        auth_index: req.auth_index,
        models: Vec::new(),
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// POST /v0/management/api-call
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ApiCallRequest {
    auth_index: String,
    method: String,
    url: String,
    #[serde(default)]
    header: Option<HashMap<String, String>>,
    #[serde(default)]
    data: Option<String>,
}

#[derive(Debug, Serialize)]
struct ApiCallResponse {
    status_code: u16,
    body: String,
    header: HashMap<String, String>,
}

/// SSRF allowlist for `/api-call`: https only, no userinfo, no fragment,
/// default port, and an exact (provider, host, path, method) match. Any
/// deviation is rejected — this endpoint must never become a general
/// purpose proxy for stored credentials.
fn is_allowed_target(slug: &str, method: &str, parsed: &url::Url) -> bool {
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.fragment().is_some() {
        return false;
    }
    if parsed.query().is_some() {
        return false;
    }
    // `port()` is `None` for the scheme default (443 for https), but accept
    // an explicit 443 too, in case parsing ever preserves it.
    if !matches!(parsed.port(), None | Some(443)) {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let is_get = method.eq_ignore_ascii_case("GET");
    let is_post = method.eq_ignore_ascii_case("POST");
    match slug {
        "chatgpt" => {
            host == "chatgpt.com"
                && ((is_get && parsed.path() == "/backend-api/wham/usage")
                    || (is_get && parsed.path() == "/backend-api/wham/rate-limit-reset-credits")
                    || (is_post
                        && parsed.path() == "/backend-api/wham/rate-limit-reset-credits/consume")
                    || (is_get && parsed.path() == "/backend-api/codex/rate-limit-reset-credits"))
        }
        "claude" => {
            host == "api.anthropic.com"
                && is_get
                && (parsed.path() == "/api/oauth/usage" || parsed.path() == "/api/oauth/profile")
        }
        _ => false,
    }
}

fn upstream_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Caller headers with `$TOKEN$` replaced by the real access token and
/// hop-by-hop / framing headers dropped.
pub(crate) fn substitute_token_headers(
    headers: &HashMap<String, String>,
    token: &str,
) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            !REQUEST_DROP_HEADERS
                .iter()
                .any(|d| name.trim().eq_ignore_ascii_case(d))
        })
        .map(|(name, value)| (name.clone(), value.replace("$TOKEN$", token)))
        .collect()
}

/// Response headers safe to hand back to the caller: credential-bearing
/// headers never leave the process.
pub(crate) fn filter_response_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (name, value) in headers.iter() {
        if RESPONSE_DROP_HEADERS
            .iter()
            .any(|d| name.as_str().eq_ignore_ascii_case(d))
        {
            continue;
        }
        let text = value
            .to_str()
            .map(str::to_string)
            .unwrap_or_else(|_| String::from_utf8_lossy(value.as_bytes()).into_owned());
        out.insert(name.as_str().to_string(), text);
    }
    out
}

/// Credential material extracted from a stored secret for one `/api-call`.
#[derive(Debug, Clone)]
struct CredInfo {
    access_token: String,
    refresh_token: Option<String>,
    /// ChatGPT account id for the `Chatgpt-Account-Id` header ("" otherwise).
    chatgpt_account_id: String,
}

/// Parse the usable access token (plus refresh/account-id where present)
/// out of a stored secret. `None` for missing/placeholder/unparseable
/// credentials — callers answer 404, never forwarding a placeholder.
fn extract_cred(slug: &str, secret: &str) -> Option<CredInfo> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return None;
    }
    match slug {
        "chatgpt" => {
            let cred = crate::adapters::chatgpt::parse_serving_cred(trimmed)?;
            if cred.access_token.trim().is_empty()
                || crate::adapters::commandcode::is_placeholder_token(&cred.access_token)
            {
                return None;
            }
            Some(CredInfo {
                access_token: cred.access_token,
                refresh_token: cred.refresh_token,
                chatgpt_account_id: cred.account_id,
            })
        }
        "claude" => {
            let cred = crate::adapters::claude::parse_serving_cred(trimmed)?;
            if cred.access_token.trim().is_empty()
                || crate::adapters::commandcode::is_placeholder_token(&cred.access_token)
            {
                return None;
            }
            Some(CredInfo {
                access_token: cred.access_token,
                refresh_token: cred.refresh_token,
                chatgpt_account_id: String::new(),
            })
        }
        _ => None,
    }
}

struct UpstreamResult {
    status: reqwest::StatusCode,
    headers: HeaderMap,
    body: String,
}

/// One upstream call with token substitution. Errors are generic (no
/// credential or header values are ever interpolated into them).
async fn do_upstream(
    slug: &str,
    method: &str,
    url: &url::Url,
    request_headers: &HashMap<String, String>,
    data: &Option<String>,
    cred: &CredInfo,
) -> Result<UpstreamResult, String> {
    let http_method = if method.eq_ignore_ascii_case("GET") {
        reqwest::Method::GET
    } else if method.eq_ignore_ascii_case("POST") {
        reqwest::Method::POST
    } else {
        // Unreachable behind `is_allowed_target`, kept total.
        reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| "invalid method".to_string())?
    };

    let substituted = substitute_token_headers(request_headers, &cred.access_token);
    let has_account_id = substituted
        .iter()
        .any(|(name, _)| name.trim().eq_ignore_ascii_case("chatgpt-account-id"));

    let mut builder = upstream_client().request(http_method, url.clone());
    for (name, value) in &substituted {
        // Skip (never panic on) caller headers that aren't valid HTTP.
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(name.trim().as_bytes()),
            axum::http::HeaderValue::from_str(value),
        ) {
            builder = builder.header(name, value);
        }
    }
    if slug == "chatgpt" && !has_account_id && !cred.chatgpt_account_id.trim().is_empty() {
        builder = builder.header("Chatgpt-Account-Id", cred.chatgpt_account_id.trim());
    }
    if let Some(body) = data {
        builder = builder.body(body.clone());
    }

    let mut resp = builder
        .send()
        .await
        .map_err(|_| "upstream request failed".to_string())?;
    let status = resp.status();
    let headers = resp.headers().clone();

    // Cap the body read at 1 MiB: never silently truncate — an oversized
    // body or a mid-body read error is an upstream failure (502), since a
    // truncated prefix would masquerade as valid JSON with HTTP 200.
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_UPSTREAM_BODY - buf.len();
                if chunk.len() > remaining {
                    return Err("upstream response exceeds 1 MiB".to_string());
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return Err("upstream request failed".to_string()),
        }
    }

    Ok(UpstreamResult {
        status,
        headers,
        body: String::from_utf8_lossy(&buf).into_owned(),
    })
}

fn upstream_to_response(result: UpstreamResult) -> Response {
    Json(ApiCallResponse {
        status_code: result.status.as_u16(),
        body: result.body,
        header: filter_response_headers(&result.headers),
    })
    .into_response()
}

async fn api_call(State(state): State<AppState>, Json(req): Json<ApiCallRequest>) -> Response {
    let Some((slug, account_id)) = parse_auth_index(&req.auth_index) else {
        return error_response(StatusCode::NOT_FOUND, "unknown auth_index");
    };
    if !account_exists(&state.pool, &slug, &account_id).await {
        return error_response(StatusCode::NOT_FOUND, "unknown auth_index");
    }

    let parsed = match url::Url::parse(&req.url) {
        Ok(parsed) => parsed,
        Err(_) => return error_response(StatusCode::FORBIDDEN, "disallowed target url"),
    };
    if !is_allowed_target(&slug, &req.method, &parsed) {
        return error_response(StatusCode::FORBIDDEN, "disallowed target url");
    }

    let secret = match crate::secrets::read_raw_token_async(slug.clone(), account_id.clone()).await
    {
        Ok(secret) => secret,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "no credential for auth_index"),
    };
    let Some(cred) = extract_cred(&slug, &secret) else {
        return error_response(StatusCode::NOT_FOUND, "no credential for auth_index");
    };

    let empty_headers: HashMap<String, String> = HashMap::new();
    let request_headers = req.header.as_ref().unwrap_or(&empty_headers);

    let first = match do_upstream(
        &slug,
        &req.method,
        &parsed,
        request_headers,
        &req.data,
        &cred,
    )
    .await
    {
        Ok(result) => result,
        Err(msg) => return error_response(StatusCode::BAD_GATEWAY, &msg),
    };

    // 401 with a refreshable credential: singleflight-refresh once and
    // retry the upstream call exactly once. Any refresh failure falls
    // back to returning the original 401 response untouched.
    let has_refresh = cred
        .refresh_token
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    if first.status != reqwest::StatusCode::UNAUTHORIZED || !has_refresh {
        return upstream_to_response(first);
    }

    let retry_cred: Option<CredInfo> = {
        let lock = crate::oauth::refresh_lock_for(&slug, &account_id);
        let _guard = lock.lock().await;
        // Re-read inside the lock: a concurrent request may already have
        // rotated the token (singleflight leader), in which case we just
        // retry with the fresh credential. A failed read means the
        // credential is gone (account deleted mid-request) — never fall
        // back to the pre-delete secret, and never refresh+persist it.
        let fresh_secret = match crate::secrets::read_raw_token_async(slug.clone(), account_id.clone()).await {
            Ok(secret) if !secret.trim().is_empty() => secret,
            // Read failed or slot is empty/placeholder (deleted mid-request):
            // never refresh with the pre-lock credential.
            _ => return upstream_to_response(first),
        };
        match extract_cred(&slug, &fresh_secret) {
            Some(fresh) if fresh.access_token != cred.access_token => Some(fresh),
            fresh_cred => {
                let refresh_token = fresh_cred
                    .as_ref()
                    .and_then(|c| c.refresh_token.clone())
                    .filter(|r| !r.trim().is_empty())
                    .or_else(|| cred.refresh_token.clone());
                match refresh_token {
                    None => None,
                    Some(refresh_token) => {
                        let refreshed = match slug.as_str() {
                            "chatgpt" => {
                                crate::adapters::chatgpt::refresh_access_token(&refresh_token).await
                            }
                            _ => crate::oauth::refresh_claude_token(&refresh_token).await,
                        };
                        match refreshed {
                            Ok((access, rotated)) if !access.trim().is_empty() => {
                                // Persist best-effort off-thread; a raw (non-JSON)
                                // secret has nowhere to merge into and still retries.
                                if let Some(payload) = crate::oauth::refreshed_payload(
                                    &fresh_secret,
                                    &access,
                                    rotated.as_deref(),
                                ) {
                                    let slug_store = slug.clone();
                                    let account_store = account_id.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        crate::secrets::store_raw_token(
                                            &slug_store,
                                            &account_store,
                                            &payload,
                                        )
                                    })
                                    .await;
                                }
                                Some(CredInfo {
                                    access_token: access,
                                    refresh_token: rotated.or_else(|| cred.refresh_token.clone()),
                                    chatgpt_account_id: fresh_cred
                                        .as_ref()
                                        .map(|c| c.chatgpt_account_id.clone())
                                        .filter(|id| !id.trim().is_empty())
                                        .unwrap_or_else(|| cred.chatgpt_account_id.clone()),
                                })
                            }
                            _ => None,
                        }
                    }
                }
            }
        }
    };

    let Some(retry_cred) = retry_cred else {
        return upstream_to_response(first);
    };
    match do_upstream(
        &slug,
        &req.method,
        &parsed,
        request_headers,
        &req.data,
        &retry_cred,
    )
    .await
    {
        Ok(result) => upstream_to_response(result),
        Err(_) => upstream_to_response(first),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.parse().expect("header value"));
        }
        headers
    }

    #[test]
    fn management_path_matching() {
        assert!(is_management_path("/v0/management"));
        assert!(is_management_path("/v0/management/auth-files"));
        assert!(is_management_path("/v0/management/api-call"));
        assert!(!is_management_path("/v0/managementx"));
        assert!(!is_management_path("/v0/managemen"));
        assert!(!is_management_path("/v1/chat/completions"));
        assert!(!is_management_path(""));
    }

    #[test]
    fn auth_index_round_trip_including_colons() {
        for (slug, account) in [("chatgpt", "user@example.com"), ("claude", "key-abc123")] {
            let formatted = format_auth_index(slug, account);
            assert_eq!(
                parse_auth_index(&formatted),
                Some((slug.to_string(), account.to_string()))
            );
        }
        // Colons inside account_id survive (split on the first ':' only).
        let formatted = format_auth_index("chatgpt", "a:b:c@example.com");
        assert_eq!(
            parse_auth_index(&formatted),
            Some(("chatgpt".to_string(), "a:b:c@example.com".to_string()))
        );
    }

    #[test]
    fn auth_index_rejects_invalid() {
        assert_eq!(parse_auth_index(""), None);
        assert_eq!(parse_auth_index("nocolon"), None);
        assert_eq!(parse_auth_index(":account"), None);
        assert_eq!(parse_auth_index("chatgpt:"), None);
        assert_eq!(parse_auth_index("unknown:account"), None);
        assert_eq!(parse_auth_index("CHATGPT:account"), None);
        assert_eq!(parse_auth_index("codex:account"), None);
    }

    #[test]
    fn provider_name_mapping() {
        assert_eq!(provider_name_for("chatgpt"), Some("codex"));
        assert_eq!(provider_name_for("claude"), Some("claude"));
        assert_eq!(provider_name_for("antigravity"), Some("antigravity"));
        assert_eq!(provider_name_for("commandcode"), Some("commandcode"));
        assert_eq!(provider_name_for("opencode"), Some("opencode"));
        assert_eq!(provider_name_for("codex"), None);
        assert_eq!(provider_name_for(""), None);
    }

    #[test]
    fn management_auth_accepts_bearer_and_management_key() {
        // Bearer, exact scheme casing.
        assert!(management_authorized(
            &headers_with(&[("authorization", "Bearer s3cret")]),
            Some("s3cret")
        )
        .is_ok());
        // Lowercase / uppercase scheme (RFC 9110: scheme is case-insensitive).
        assert!(management_authorized(
            &headers_with(&[("authorization", "bearer s3cret")]),
            Some("s3cret")
        )
        .is_ok());
        assert!(management_authorized(
            &headers_with(&[("authorization", "BEARER s3cret")]),
            Some("s3cret")
        )
        .is_ok());
        // X-Management-Key header.
        assert!(management_authorized(
            &headers_with(&[("x-management-key", "s3cret")]),
            Some("s3cret")
        )
        .is_ok());
        // Either credential suffices when both are present.
        assert!(management_authorized(
            &headers_with(&[
                ("authorization", "Bearer wrong"),
                ("x-management-key", "s3cret")
            ]),
            Some("s3cret")
        )
        .is_ok());
    }

    #[test]
    fn management_auth_rejects_missing_invalid_and_unconfigured() {
        // Missing headers entirely.
        assert_eq!(
            management_authorized(&HeaderMap::new(), Some("s3cret")),
            Err("missing management key")
        );
        // Wrong key (both spellings).
        assert_eq!(
            management_authorized(
                &headers_with(&[("authorization", "Bearer wrong")]),
                Some("s3cret")
            ),
            Err("invalid management key")
        );
        assert_eq!(
            management_authorized(
                &headers_with(&[("x-management-key", "wrong")]),
                Some("s3cret")
            ),
            Err("invalid management key")
        );
        // Wrong scheme / malformed bearer.
        assert_eq!(
            management_authorized(
                &headers_with(&[("authorization", "Basic s3cret")]),
                Some("s3cret")
            ),
            Err("invalid management key")
        );
        assert_eq!(
            management_authorized(
                &headers_with(&[("authorization", "Bearer")]),
                Some("s3cret")
            ),
            Err("invalid management key")
        );
        assert_eq!(
            management_authorized(
                &headers_with(&[("authorization", "Bearers3cret")]),
                Some("s3cret")
            ),
            Err("invalid management key")
        );
        // Interior whitespace is malformed even when it matches the expected
        // string byte-for-byte.
        assert_eq!(
            management_authorized(
                &headers_with(&[("authorization", "Bearer s3 cret")]),
                Some("s3 cret")
            ),
            Err("invalid management key")
        );
        // Fail closed when no key is configured at all.
        assert_eq!(
            management_authorized(&headers_with(&[("authorization", "Bearer s3cret")]), None),
            Err("invalid management key")
        );
        assert_eq!(
            management_authorized(&headers_with(&[("x-management-key", "s3cret")]), Some("")),
            Err("invalid management key")
        );
        assert_eq!(
            management_authorized(
                &headers_with(&[("x-management-key", "s3cret")]),
                Some("   ")
            ),
            Err("invalid management key")
        );
    }

    fn allowed(slug: &str, method: &str, url: &str) -> bool {
        is_allowed_target(slug, method, &url::Url::parse(url).expect("url"))
    }

    #[test]
    fn allowlist_permits_exact_endpoints() {
        assert!(allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits"
        ));
        assert!(allowed(
            "chatgpt",
            "POST",
            "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume"
        ));
        assert!(allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/codex/rate-limit-reset-credits"
        ));
        assert!(allowed(
            "claude",
            "GET",
            "https://api.anthropic.com/api/oauth/usage"
        ));
        assert!(allowed(
            "claude",
            "GET",
            "https://api.anthropic.com/api/oauth/profile"
        ));
        // The explicit default port is fine.
        assert!(allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com:443/backend-api/wham/usage"
        ));
        // Query strings are rejected: no allowlisted endpoint uses them.
        assert!(!allowed(
            "claude",
            "GET",
            "https://api.anthropic.com/api/oauth/usage?x=1"
        ));
    }

    #[test]
    fn allowlist_blocks_everything_else() {
        // Scheme / host tricks.
        assert!(!allowed(
            "chatgpt",
            "GET",
            "http://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://localhost/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://127.0.0.1/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com.evil.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://evil.chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://notchatgpt.com/backend-api/wham/usage"
        ));
        // Userinfo, non-default port, fragment.
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://user@chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://user:pass@chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com:8443/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/usage#frag"
        ));
        // Wrong method for the path.
        assert!(!allowed(
            "chatgpt",
            "POST",
            "https://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume"
        ));
        assert!(!allowed(
            "chatgpt",
            "DELETE",
            "https://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "claude",
            "POST",
            "https://api.anthropic.com/api/oauth/usage"
        ));
        // Wrong provider for the host, unknown slug, path lookalikes.
        assert!(!allowed(
            "claude",
            "GET",
            "https://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://api.anthropic.com/api/oauth/usage"
        ));
        assert!(!allowed(
            "antigravity",
            "GET",
            "https://chatgpt.com/backend-api/wham/usage"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/usage/extra"
        ));
        assert!(!allowed(
            "chatgpt",
            "GET",
            "https://chatgpt.com/backend-api/wham/usag"
        ));
        assert!(!allowed("chatgpt", "GET", "https://chatgpt.com/"));
    }

    #[test]
    fn substitute_token_headers_replaces_and_drops() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), "Bearer $TOKEN$".to_string());
        headers.insert("X-Custom".to_string(), "prefix-$TOKEN$-suffix".to_string());
        headers.insert("Host".to_string(), "evil.example".to_string());
        headers.insert("content-length".to_string(), "999".to_string());
        headers.insert("Connection".to_string(), "keep-alive".to_string());
        headers.insert("Transfer-Encoding".to_string(), "chunked".to_string());
        headers.insert("Accept".to_string(), "application/json".to_string());

        let out = substitute_token_headers(&headers, "real-token");
        let get = |name: &str| {
            out.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("authorization").as_deref(), Some("Bearer real-token"));
        assert_eq!(get("x-custom").as_deref(), Some("prefix-real-token-suffix"));
        assert_eq!(get("accept").as_deref(), Some("application/json"));
        assert_eq!(get("host"), None);
        assert_eq!(get("content-length"), None);
        assert_eq!(get("connection"), None);
        assert_eq!(get("transfer-encoding"), None);
        // The real token only ever lands in the substituted values.
        assert!(out.iter().all(|(_, v)| !v.contains("$TOKEN$")));
    }

    #[test]
    fn filter_response_headers_drops_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().unwrap());
        headers.insert("set-cookie", "session=secret".parse().unwrap());
        headers.insert("cookie", "session=secret".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("x-request-id", "abc-123".parse().unwrap());

        let out = filter_response_headers(&headers);
        assert!(!out.contains_key("authorization"));
        assert!(!out.contains_key("set-cookie"));
        assert!(!out.contains_key("cookie"));
        assert_eq!(
            out.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(out.get("x-request-id").map(String::as_str), Some("abc-123"));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn extract_cred_parses_stored_and_raw() {
        let stored = serde_json::json!({
            "access_token": "at-1",
            "refresh_token": "rt-1",
            "id_token": null,
            "account_id": "acc-1",
            "email": "e@example.com",
            "expires_in": null,
        })
        .to_string();
        let cred = extract_cred("chatgpt", &stored).expect("stored chatgpt cred");
        assert_eq!(cred.access_token, "at-1");
        assert_eq!(cred.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(cred.chatgpt_account_id, "acc-1");

        let raw = extract_cred("chatgpt", "raw-token-xyz").expect("raw chatgpt cred");
        assert_eq!(raw.access_token, "raw-token-xyz");
        assert_eq!(raw.refresh_token, None);

        let claude_cred = extract_cred("claude", &stored).expect("stored claude cred");
        assert_eq!(claude_cred.access_token, "at-1");
        assert_eq!(claude_cred.refresh_token.as_deref(), Some("rt-1"));

        // Missing / placeholder / wrong-shape credentials parse to None.
        assert!(extract_cred("chatgpt", "").is_none());
        assert!(extract_cred("chatgpt", "dummy").is_none());
        assert!(extract_cred("chatgpt", "no-key-required").is_none());
        assert!(extract_cred("claude", "").is_none());
        assert!(extract_cred("antigravity", &stored).is_none());
    }
}
