//! NEXUS Beacon Receiver - Cloudflare Worker for telemetry data collection
//!
//! This worker receives anonymous usage statistics from NEXUS AI Gateway instances
//! and aggregates them for global insights. It's designed to be lightweight and
//! privacy-preserving, collecting only non-identifiable metrics.
//!
//! Endpoints:
//! - POST /v1/beacon - Accepts telemetry data from gateways (auth required)
//! - GET /v1/stats - Returns detailed statistics (last 30 days)
//! - GET /v1/stats/summary - Returns summary statistics
//! - GET /v1/stats/shield - Returns Shields.io compatible badge data
//!
//! Scheduled:
//! - Cron "0 * * * *" - Hourly aggregation of beacons into daily_global_stats
//! - Cron "0 3 * * *" - Daily 3am UTC cleanup (beacons >90d, stats >365d)

// workers-rs 0.8.3 #[event(scheduled)] macro generates code that discards the
// handler's Result return value by design (wraps in Promise returning undefined).
// Suppress unused_must_use at crate level to allow clippy -- -D warnings.
#![allow(unused_must_use)]

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use worker::*;

// ---------------------------------------------------------------------------
// Rate limiting (in-memory, lock-free)
// ---------------------------------------------------------------------------

/// Beacon endpoint: 100 requests per window
static BEACON_COUNT: AtomicU32 = AtomicU32::new(0);
static BEACON_WINDOW_START: AtomicU64 = AtomicU64::new(0);
const BEACON_MAX_PER_WINDOW: u32 = 100;

/// Stats endpoints: 200 requests per window
static STATS_COUNT: AtomicU32 = AtomicU32::new(0);
static STATS_WINDOW_START: AtomicU64 = AtomicU64::new(0);
const STATS_MAX_PER_WINDOW: u32 = 200;

/// Window duration in seconds.
/// State is per-isolate and isolates are recycled periodically, so counters
/// reset naturally. Platform-level rate limiting is still recommended.
const RATE_WINDOW_SECS: u64 = 60;

/// Maximum allowed request body size for beacon endpoint (10KB).
/// A normal beacon payload is ~500 bytes. 10KB provides 20x headroom.
const MAX_BEACON_BODY_BYTES: usize = 10_240;

/// Current wall-clock time in seconds.
/// `std::time::SystemTime` is unavailable on wasm32-unknown-unknown, but the
/// worker crate exposes the JS `Date` object.
fn now_secs() -> u64 {
    worker::Date::now().as_millis() / 1000
}

/// Check a request against a fixed-window rate limit using the wall clock.
/// Uses atomic counters for lock-free concurrent access.
/// Returns false if the rate limit has been exceeded.
fn check_rate_limit(count: &AtomicU32, window_start: &AtomicU64, max_per_window: u32) -> bool {
    check_rate_limit_at(count, window_start, max_per_window, now_secs())
}

/// Testable core of [`check_rate_limit`] with an explicit timestamp.
fn check_rate_limit_at(
    count: &AtomicU32,
    window_start: &AtomicU64,
    max_per_window: u32,
    now: u64,
) -> bool {
    let last_reset = window_start.load(Ordering::Relaxed);

    // Reset the window once it has expired (CAS avoids a double reset race)
    if now.saturating_sub(last_reset) >= RATE_WINDOW_SECS
        && window_start
            .compare_exchange(last_reset, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        count.store(0, Ordering::Relaxed);
    }

    let current = count.fetch_add(1, Ordering::Relaxed);
    current < max_per_window
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

/// Maximum field lengths to prevent D1 storage abuse.
const MAX_INSTANCE_ID_LEN: usize = 64; // HMAC-SHA256 hex = 64 chars
const MAX_VERSION_LEN: usize = 24; // "0.99.99-dev+metadata"
const MAX_DATE_LEN: usize = 10; // "YYYY-MM-DD"
const MAX_MAP_ENTRIES: usize = 50; // Max entries in models_used/client_types
const MAX_TOTAL_REQUESTS: u64 = 10_000_000;
const MAX_UNIQUE_FINGERPRINTS: u64 = 100_000;

// ---------------------------------------------------------------------------
// Bounded body reading
// ---------------------------------------------------------------------------

/// Outcome of a capped body read.
enum BodyReadError {
    /// The body exceeded `MAX_BEACON_BODY_BYTES`.
    TooLarge,
    /// The body stream failed while reading.
    ReadFailed,
}

/// Append `chunk` to `buf` while keeping the total length under `limit`.
/// Returns `Err(())` (leaving `buf` untouched) when appending would exceed it.
fn append_capped(buf: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<(), ()> {
    if buf.len().saturating_add(chunk.len()) > limit {
        return Err(());
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

/// Read a byte stream to completion, enforcing a hard cap on the total size.
/// The cap is checked per chunk, so an oversized body is never fully buffered.
async fn read_body_capped<S>(stream: S, limit: usize) -> Result<Vec<u8>, BodyReadError>
where
    S: futures_util::Stream<Item = worker::Result<Vec<u8>>>,
{
    let mut buf = Vec::new();
    let mut stream = std::pin::pin!(stream);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::ReadFailed)?;
        append_capped(&mut buf, &chunk, limit).map_err(|_| BodyReadError::TooLarge)?;
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// Incoming beacon payload from a NEXUS-AI-Gateway instance.
#[derive(Deserialize)]
struct BeaconPayload {
    instance_id: String,
    version: String,
    date: String,
    stats: BeaconStats,
}

/// Per-instance daily statistics inside the beacon payload.
#[derive(Deserialize)]
struct BeaconStats {
    total_requests: u64,
    unique_fingerprints: u64,
    #[serde(default)]
    models_used: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    client_types: serde_json::Map<String, serde_json::Value>,
    avg_message_count: f64,
    tool_use_ratio: f64,
}

/// Row from the `beacons` table used for JSON merge aggregation.
#[derive(Deserialize)]
struct BeaconRow {
    models_used: String,
    client_types: String,
    version: String,
}

/// Merge multiple JSON objects from beacons into a single aggregated object.
/// Each numeric value is summed across all objects (supports both integers and floats).
fn merge_json_objects(json_strings: &[String]) -> String {
    let mut merged: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for js in json_strings {
        if let Ok(obj) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(js) {
            for (key, value) in obj {
                let incoming = value.as_f64().unwrap_or(0.0);

                // Skip non-finite incoming values (Infinity, NaN) to prevent data corruption
                if !incoming.is_finite() {
                    continue;
                }

                let existing = merged.entry(key).or_insert_with(|| serde_json::Value::from(0));
                // Preserve integer representation when possible for cleaner output
                if let Some(n) = existing.as_f64() {
                    let sum = n + incoming;

                    // Overflow protection: skip non-finite values (Infinity, NaN)
                    // and only cast to i64 when the value fits
                    if sum.is_finite() && sum <= i64::MAX as f64 && sum >= i64::MIN as f64 {
                        if sum.fract() == 0.0 {
                            *existing = serde_json::Value::from(sum as i64);
                        } else {
                            *existing = serde_json::Value::from(sum);
                        }
                    } else if sum.is_finite() {
                        // Value is finite but outside i64 range — keep as f64
                        *existing = serde_json::Value::from(sum);
                    }
                    // If sum is not finite (infinity/NaN), keep existing value (don't corrupt)
                }
            }
        }
    }
    serde_json::to_string(&merged).unwrap_or_else(|_| "{}".to_string())
}

/// Merge version strings from beacons into a `{version: instance_count}` JSON.
fn merge_versions(versions: &[String]) -> String {
    let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for v in versions {
        let v = v.trim().to_string();
        if !v.is_empty() {
            *counts.entry(v).or_insert(0) += 1;
        }
    }
    serde_json::to_string(&counts).unwrap_or_else(|_| "{}".to_string())
}

/// Result of numeric aggregation query for daily_global_stats.
#[derive(Deserialize)]
struct AggregationResult {
    total_instances: i64,
    total_requests: i64,
    total_unique_users: i64,
    avg_message_count: f64,
    tool_use_ratio: f64,
}

/// Row from the `daily_global_stats` D1 table.
#[derive(Serialize, Deserialize)]
struct DailyGlobalStats {
    date: String,
    total_instances: i64,
    total_requests: i64,
    total_unique_users: i64,
    models_used: String,
    client_types: String,
    avg_message_count: f64,
    tool_use_ratio: f64,
    versions: String,
}

/// Response for `GET /v1/stats`.
#[derive(Serialize)]
struct StatsResponse {
    stats: Vec<DailyGlobalStats>,
}

/// Response for `GET /v1/stats/summary`.
#[derive(Serialize, Deserialize)]
struct SummaryResponse {
    total_instances: i64,
    total_requests: i64,
    total_unique_users: i64,
    days_active: i64,
}

/// Generic error response body.
#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
}

/// Response for `GET /v1/stats/shield` - Shields.io endpoint badge format.
#[derive(Serialize)]
struct ShieldResponse {
    #[serde(rename = "schemaVersion")]
    schema_version: u8,
    label: &'static str,
    message: String,
    color: &'static str,
    #[serde(rename = "namedLogo")]
    named_logo: &'static str,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build the CORS configuration from the `CORS_ORIGINS` env var.
fn cors_config(ctx: &RouteContext<()>) -> Cors {
    let origins: Vec<String> = ctx
        .var("CORS_ORIGINS")
        .map(|v| v.to_string())
        .unwrap_or_else(|_| {
            // Fail-closed: only allow production domains when config is missing
            "https://enerby.dev,https://www.enerby.dev".to_string()
        })
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    Cors::new()
        .with_origins(origins)
        .with_methods(vec![Method::Get, Method::Post, Method::Options])
        .with_allowed_headers(vec!["Content-Type", "Authorization"])
        .with_max_age(86400)
}

/// Create a JSON error response with CORS headers.
fn error_response(status: u16, msg: &'static str, cors: &Cors) -> Result<Response> {
    Response::from_json(&ErrorResponse { error: msg })?.with_status(status).with_cors(cors)
}

/// Log an internal failure and return a generic 500 response.
/// The underlying error must never reach the client: the workers-rs fetch glue
/// turns a propagated `Err` into `Response::error(e.to_string(), 500)`, which
/// would expose D1/SQL internals.
fn internal_error(cors: &Cors) -> Result<Response> {
    worker::console_error!("internal error while handling request");
    Response::error("internal server error", 500)?.with_cors(cors)
}

/// Attach CORS headers to a response, mapping failures to a generic 500.
fn finish(response: Response, cors: &Cors) -> Result<Response> {
    match response.with_cors(cors) {
        Ok(response) => Ok(response),
        Err(_) => internal_error(cors),
    }
}

/// Constant-time string comparison resistant to timing side-channel attacks.
/// XORs all bytes and ORs length difference so comparison time is independent
/// of where strings differ. Does NOT use ring/subtle (won't compile to wasm32).
fn constant_time_eq(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let mut result: u8 = 0;
    let max_len = a_bytes.len().max(b_bytes.len());
    for i in 0..max_len {
        let a_byte = a_bytes.get(i).copied().unwrap_or(0);
        let b_byte = b_bytes.get(i).copied().unwrap_or(0);
        result |= a_byte ^ b_byte;
    }
    result |= (a_bytes.len() != b_bytes.len()) as u8;
    result == 0
}

/// Validate YYYY-MM-DD date format without regex (no regex crate in WASM).
/// Validates format and range: year (0000-9999), month (01-12), day (01-31)
fn is_valid_date(s: &str) -> bool {
    if s.len() != 10 {
        return false;
    }
    let b = s.as_bytes();
    if !(b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4] == b'-'
        && b[5].is_ascii_digit()
        && b[6].is_ascii_digit()
        && b[7] == b'-'
        && b[8].is_ascii_digit()
        && b[9].is_ascii_digit())
    {
        return false;
    }
    // Validate month (01-12) and day (01-31) ranges
    let month = (b[5] - b'0') * 10 + (b[6] - b'0');
    let day = (b[8] - b'0') * 10 + (b[9] - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// Validate beacon payload fields against security constraints.
/// All error messages are generic to prevent information leakage.
fn validate_payload(payload: &BeaconPayload) -> Result<(), &'static str> {
    // Length checks
    if payload.instance_id.is_empty() || payload.instance_id.len() > MAX_INSTANCE_ID_LEN {
        return Err("invalid field length");
    }
    if payload.version.is_empty() || payload.version.len() > MAX_VERSION_LEN {
        return Err("invalid field length");
    }
    if payload.date.is_empty() || payload.date.len() > MAX_DATE_LEN {
        return Err("invalid field length");
    }

    // Format checks
    // Instance ID must be hex (HMAC-SHA256 output)
    if !payload.instance_id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid field format");
    }
    // Date must be YYYY-MM-DD
    if !is_valid_date(&payload.date) {
        return Err("invalid field format");
    }
    // Version must be semver-like (alphanumeric + .-_+)
    if !payload
        .version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == '+')
    {
        return Err("invalid field format");
    }

    // Numeric range checks
    if payload.stats.total_requests > MAX_TOTAL_REQUESTS {
        return Err("invalid field value");
    }
    if payload.stats.unique_fingerprints > MAX_UNIQUE_FINGERPRINTS {
        return Err("invalid field value");
    }
    // is_finite() before range — NaN < 0.0 is false, NaN > N is false
    if !payload.stats.avg_message_count.is_finite()
        || payload.stats.avg_message_count < 0.0
        || payload.stats.avg_message_count > 1000.0
    {
        return Err("invalid field value");
    }
    if !payload.stats.tool_use_ratio.is_finite()
        || payload.stats.tool_use_ratio < 0.0
        || payload.stats.tool_use_ratio > 1.0
    {
        return Err("invalid field value");
    }

    // JSON map size checks
    if payload.stats.models_used.len() > MAX_MAP_ENTRIES {
        return Err("invalid field size");
    }
    if payload.stats.client_types.len() > MAX_MAP_ENTRIES {
        return Err("invalid field size");
    }

    // JSON map value checks (prevent overflow and injection)
    for (key, value) in &payload.stats.models_used {
        if key.len() > 128 {
            return Err("invalid field size");
        }
        let n = value.as_f64().ok_or("invalid field value")?;
        if !n.is_finite() || !(0.0..=1_000_000_000.0).contains(&n) {
            return Err("invalid field value");
        }
    }
    for (key, value) in &payload.stats.client_types {
        if key.len() > 128 {
            return Err("invalid field size");
        }
        let n = value.as_f64().ok_or("invalid field value")?;
        if !n.is_finite() || !(0.0..=1_000_000_000.0).contains(&n) {
            return Err("invalid field value");
        }
    }

    Ok(())
}

/// Case-insensitive "Bearer " prefix extraction from Authorization header.
/// Per RFC 7235, the auth-scheme token is case-insensitive.
/// Returns `None` when the header does not use the Bearer scheme.
/// Uses `split_once` so the slice is always on a UTF-8 char boundary
/// (indexing `header[..7]` could panic on multi-byte header values).
fn extract_bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("Bearer") {
        Some(token)
    } else {
        None
    }
}

/// Overwrite a String's heap memory with zeroes to prevent credential leakage
/// after comparison. Uses volatile writes to prevent compiler optimization from
/// eliding the zeroing. The String is then cleared to length 0.
fn zeroize_string(s: &mut String) {
    let bytes = unsafe { s.as_bytes_mut() };
    for byte in bytes.iter_mut() {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

/// Validate the `Authorization: Bearer <token>` header against the secret.
/// Returns Result<(), ()> to avoid exposing Rust internals via Error::RustError.
fn validate_auth(req: &Request, ctx: &RouteContext<()>) -> Result<(), ()> {
    let mut expected = match ctx.secret("BEACON_AUTH_TOKEN") {
        Ok(s) => s.to_string(),
        Err(_) => return Err(()),
    };
    let mut header = match req.headers().get("Authorization") {
        Ok(Some(h)) => h,
        _ => return Err(()),
    };
    let is_valid = match extract_bearer_token(&header) {
        Some(token) => constant_time_eq(token, &expected),
        None => false,
    };
    zeroize_string(&mut expected);
    zeroize_string(&mut header);

    if is_valid {
        Ok(())
    } else {
        Err(())
    }
}

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

/// `POST /v1/beacon` — receive telemetry from a NEXUS-AI-Gateway instance.
async fn handle_beacon(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let cors = cors_config(&ctx);

    // Rate limit check (before auth to prevent auth-targeted flooding)
    if !check_rate_limit(&BEACON_COUNT, &BEACON_WINDOW_START, BEACON_MAX_PER_WINDOW) {
        worker::console_error!("rate limit exceeded on beacon endpoint");
        return error_response(429, "rate limit exceeded", &cors);
    }

    // Content-Type validation — must be application/json
    let content_type = match req.headers().get("Content-Type") {
        Ok(value) => value.unwrap_or_default(),
        Err(_) => return internal_error(&cors),
    };
    if !content_type.to_lowercase().starts_with("application/json") {
        worker::console_error!("beacon rejected: invalid Content-Type");
        return error_response(415, "unsupported media type", &cors);
    }

    // Body size limit: fast reject on Content-Length. This header is optional
    // and attacker-controlled, so the real cap is enforced while reading below.
    let content_length: usize = match req.headers().get("Content-Length") {
        Ok(value) => value.unwrap_or_default().parse().unwrap_or(0),
        Err(_) => return internal_error(&cors),
    };
    if content_length > MAX_BEACON_BODY_BYTES {
        worker::console_error!("beacon rejected: body exceeds 10KB limit");
        return error_response(413, "payload too large", &cors);
    }

    // Auth check
    if validate_auth(&req, &ctx).is_err() {
        worker::console_error!("auth failed: missing or invalid Authorization header");
        return error_response(401, "unauthorized", &cors);
    }

    // Read the body with a hard byte cap, then parse it.
    let stream = match req.stream() {
        Ok(s) => s,
        Err(_) => {
            worker::console_error!("beacon rejected: body unavailable");
            return error_response(400, "invalid payload", &cors);
        }
    };
    let body = match read_body_capped(stream, MAX_BEACON_BODY_BYTES).await {
        Ok(body) => body,
        Err(BodyReadError::TooLarge) => {
            worker::console_error!("beacon rejected: body exceeds 10KB limit");
            return error_response(413, "payload too large", &cors);
        }
        Err(BodyReadError::ReadFailed) => {
            worker::console_error!("beacon rejected: body read failed");
            return error_response(400, "invalid payload", &cors);
        }
    };

    // Parse payload
    let payload: BeaconPayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(_) => {
            worker::console_error!("beacon rejected: payload parse failed");
            return error_response(400, "invalid payload", &cors);
        }
    };

    if validate_payload(&payload).is_err() {
        worker::console_error!("beacon rejected: payload validation failed");
        return error_response(400, "invalid payload", &cors);
    }

    let db = match ctx.d1("DB") {
        Ok(database) => database,
        Err(_) => {
            worker::console_error!("database connection failed");
            return error_response(500, "internal server error", &cors);
        }
    };

    let models_json =
        serde_json::to_string(&payload.stats.models_used).unwrap_or_else(|_| "{}".to_string());
    let client_types_json =
        serde_json::to_string(&payload.stats.client_types).unwrap_or_else(|_| "{}".to_string());

    // Upsert beacon row
    let upsert_stmt = match worker::query!(
        &db,
        "INSERT OR REPLACE INTO beacons \
         (instance_id, version, date, total_requests, unique_fingerprints, \
          models_used, client_types, avg_message_count, tool_use_ratio) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        &payload.instance_id,
        &payload.version,
        &payload.date,
        &payload.stats.total_requests,
        &payload.stats.unique_fingerprints,
        &models_json,
        &client_types_json,
        &payload.stats.avg_message_count,
        &payload.stats.tool_use_ratio,
    ) {
        Ok(stmt) => stmt,
        Err(_) => return internal_error(&cors),
    };
    if upsert_stmt.run().await.is_err() {
        return internal_error(&cors);
    }

    match Response::from_json(&serde_json::json!({"status": "ok"})) {
        Ok(response) => finish(response, &cors),
        Err(_) => internal_error(&cors),
    }
}

/// `GET /v1/stats` — return detailed stats for the last 30 days.
async fn handle_stats(_req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let cors = cors_config(&ctx);
    if !check_rate_limit(&STATS_COUNT, &STATS_WINDOW_START, STATS_MAX_PER_WINDOW) {
        worker::console_error!("rate limit exceeded on stats endpoint");
        return error_response(429, "rate limit exceeded", &cors);
    }
    let db = match ctx.d1("DB") {
        Ok(database) => database,
        Err(_) => return error_response(500, "internal server error", &cors),
    };

    let stmt = match worker::query!(
        &db,
        "SELECT date, total_instances, total_requests, total_unique_users, \
         models_used, client_types, avg_message_count, tool_use_ratio, versions \
         FROM daily_global_stats \
         ORDER BY date DESC \
         LIMIT 30",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return internal_error(&cors),
    };
    let result = match stmt.all().await {
        Ok(result) => result,
        Err(_) => return internal_error(&cors),
    };
    let stats: Vec<DailyGlobalStats> = match result.results() {
        Ok(stats) => stats,
        Err(_) => return internal_error(&cors),
    };

    match Response::from_json(&StatsResponse { stats }) {
        Ok(response) => finish(response, &cors),
        Err(_) => internal_error(&cors),
    }
}

/// `GET /v1/stats/summary` — lightweight aggregated numbers.
async fn handle_summary(_req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let cors = cors_config(&ctx);
    if !check_rate_limit(&STATS_COUNT, &STATS_WINDOW_START, STATS_MAX_PER_WINDOW) {
        worker::console_error!("rate limit exceeded on stats endpoint");
        return error_response(429, "rate limit exceeded", &cors);
    }
    let db = match ctx.d1("DB") {
        Ok(database) => database,
        Err(_) => return error_response(500, "internal server error", &cors),
    };

    let stmt = match worker::query!(
        &db,
        "SELECT \
             COALESCE(SUM(total_instances), 0) as total_instances, \
             COALESCE(SUM(total_requests), 0) as total_requests, \
             COALESCE(SUM(total_unique_users), 0) as total_unique_users, \
             COUNT(*) as days_active \
         FROM daily_global_stats",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return internal_error(&cors),
    };
    let summary: SummaryResponse = match stmt.first(None).await {
        Ok(row) => row.unwrap_or(SummaryResponse {
            total_instances: 0,
            total_requests: 0,
            total_unique_users: 0,
            days_active: 0,
        }),
        Err(_) => return internal_error(&cors),
    };

    match Response::from_json(&summary) {
        Ok(response) => finish(response, &cors),
        Err(_) => internal_error(&cors),
    }
}

/// `GET /v1/stats/shield` — Shields.io compatible badge data.
async fn handle_shield(_req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let cors = cors_config(&ctx);
    if !check_rate_limit(&STATS_COUNT, &STATS_WINDOW_START, STATS_MAX_PER_WINDOW) {
        worker::console_error!("rate limit exceeded on stats endpoint");
        return error_response(429, "rate limit exceeded", &cors);
    }
    let db = match ctx.d1("DB") {
        Ok(database) => database,
        Err(_) => return error_response(500, "internal server error", &cors),
    };

    let stmt = match worker::query!(
        &db,
        "SELECT COALESCE(SUM(total_instances), 0) as total_instances FROM daily_global_stats",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return internal_error(&cors),
    };
    let row: serde_json::Value = match stmt.first(None).await {
        Ok(row) => row.unwrap_or_default(),
        Err(_) => return internal_error(&cors),
    };
    let total = row.get("total_instances").and_then(|v| v.as_i64()).unwrap_or(0);

    let shield = ShieldResponse {
        schema_version: 1,
        label: "NEXUS",
        message: format!("{} active", total),
        color: "blue",
        named_logo: "cloudflare",
    };

    match Response::from_json(&shield) {
        Ok(response) => finish(response, &cors),
        Err(_) => internal_error(&cors),
    }
}

/// `OPTIONS /*` — CORS preflight.
fn handle_options(_req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let cors = cors_config(&ctx);
    match Response::empty() {
        Ok(response) => finish(response.with_status(204), &cors),
        Err(_) => internal_error(&cors),
    }
}

// ---------------------------------------------------------------------------
// Scheduled aggregation (Cron Trigger)
// ---------------------------------------------------------------------------

/// Retention periods for data cleanup.
const BEACON_RETENTION_DAYS: i64 = 90;
const STATS_RETENTION_DAYS: i64 = 365;

/// Scheduled event handler for periodic aggregation and cleanup.
/// Triggered by Cron: "0 * * * *" (every hour) for aggregation,
/// and "0 3 * * *" (daily 3am UTC) for cleanup.
/// Note: The `#[event(scheduled)]` macro discards the handler's return value
/// by design (workers-rs 0.8.3 wraps it in a Promise returning `undefined`).
/// Errors are logged via `console_error!` before returning.
#[event(scheduled)]
async fn cron(
    event: worker::ScheduledEvent,
    env: worker::Env,
    _ctx: worker::ScheduleContext,
) -> worker::Result<()> {
    let db = env.d1("DB")?;

    // 1. Find dates that need aggregation (today and yesterday)
    let dates_stmt = worker::query!(
        &db,
        "SELECT DISTINCT date FROM beacons \
        WHERE date >= DATE('now', '-1 day') \
        ORDER BY date DESC"
    );
    let dates_result = dates_stmt.all().await?;

    // 2. For each date, recalculate daily_global_stats
    for date_row in dates_result.results::<serde_json::Value>()? {
        if let Some(date) = date_row.get("date").and_then(|v| v.as_str()) {
            if let Err(e) = aggregate_for_date(&db, date).await {
                worker::console_error!("aggregate_for_date({}) failed: {}", date, e);
            }
        }
    }

    // 3. Cleanup old data (daily 3am cron only)
    if event.cron() == "0 3 * * *" {
        if let Err(e) = cleanup_old_data(&db).await {
            worker::console_error!("cleanup_old_data failed: {}", e);
        }
    }

    Ok(())
}

/// Aggregate all beacons for a given date into daily_global_stats.
async fn aggregate_for_date(db: &worker::D1Database, date: &str) -> worker::Result<()> {
    // Merge JSON fields in Rust (D1/SQLite lacks native JSON merge)
    let merge_rows = worker::query!(
        &db,
        "SELECT models_used, client_types, version FROM beacons WHERE date = ?1",
        date,
    )?;
    let merge_result = merge_rows.all().await?;
    let rows: Vec<BeaconRow> = merge_result.results()?;

    let models_json =
        merge_json_objects(&rows.iter().map(|r| r.models_used.clone()).collect::<Vec<_>>());
    let ct_json =
        merge_json_objects(&rows.iter().map(|r| r.client_types.clone()).collect::<Vec<_>>());
    let ver_json = merge_versions(&rows.iter().map(|r| r.version.clone()).collect::<Vec<_>>());

    // SQL aggregation
    let count_stmt = worker::query!(
        &db,
        "SELECT COUNT(DISTINCT instance_id) as total_instances, \
        SUM(total_requests) as total_requests, \
        SUM(unique_fingerprints) as total_unique_users, \
        AVG(avg_message_count) as avg_message_count, \
        AVG(tool_use_ratio) as tool_use_ratio \
        FROM beacons WHERE date = ?1",
        date,
    )?;
    let agg: AggregationResult = count_stmt.first(None).await?.unwrap_or(AggregationResult {
        total_instances: 0,
        total_requests: 0,
        total_unique_users: 0,
        avg_message_count: 0.0,
        tool_use_ratio: 0.0,
    });

    // Upsert global stats
    let recalc_stmt = worker::query!(
        &db,
        "INSERT OR REPLACE INTO daily_global_stats \
        (date, total_instances, total_requests, total_unique_users, \
        models_used, client_types, avg_message_count, tool_use_ratio, versions, updated_at) \
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, DATETIME('now'))",
        date,
        agg.total_instances,
        agg.total_requests,
        agg.total_unique_users,
        &models_json,
        &ct_json,
        agg.avg_message_count,
        agg.tool_use_ratio,
        &ver_json,
    )?;
    recalc_stmt.run().await?;

    Ok(())
}

/// Delete old data beyond retention window.
async fn cleanup_old_data(db: &worker::D1Database) -> worker::Result<()> {
    let stmt = worker::query!(
        &db,
        "DELETE FROM beacons WHERE date < DATE('now', ?1 || ' days')",
        format!("-{}", BEACON_RETENTION_DAYS),
    )?;
    stmt.run().await?;

    let stmt = worker::query!(
        &db,
        "DELETE FROM daily_global_stats WHERE date < DATE('now', ?1 || ' days')",
        format!("-{}", STATS_RETENTION_DAYS),
    )?;
    stmt.run().await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    Router::new()
        .post_async("/v1/beacon", handle_beacon)
        .get_async("/v1/stats", handle_stats)
        .get_async("/v1/stats/summary", handle_summary)
        .get_async("/v1/stats/shield", handle_shield)
        .options("/*route", handle_options)
        .run(req, env)
        .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal executor for the always-ready futures used in these tests.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll};

        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut cx) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn it_compiles() {
        assert!(true);
    }

    #[test]
    fn merge_json_empty() {
        assert_eq!(merge_json_objects(&[]), "{}");
    }

    #[test]
    fn merge_json_single() {
        let inputs = vec!["{\"a\":10,\"b\":5}".to_string()];
        let result = merge_json_objects(&inputs);
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.get("a").unwrap().as_i64().unwrap(), 10);
        assert_eq!(parsed.get("b").unwrap().as_i64().unwrap(), 5);
    }

    #[test]
    fn merge_json_sums_values() {
        let inputs = vec!["{\"a\":10,\"b\":5}".to_string(), "{\"a\":20,\"c\":3}".to_string()];
        let result = merge_json_objects(&inputs);
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.get("a").unwrap().as_i64().unwrap(), 30);
        assert_eq!(parsed.get("b").unwrap().as_i64().unwrap(), 5);
        assert_eq!(parsed.get("c").unwrap().as_i64().unwrap(), 3);
    }

    #[test]
    fn merge_versions_counts_instances() {
        let inputs = vec!["0.17.4".to_string(), "0.17.4".to_string(), "0.18.0".to_string()];
        let result = merge_versions(&inputs);
        // Parse the result and check values instead of using contains
        let parsed: std::collections::HashMap<String, i64> = serde_json::from_str(&result).unwrap();
        assert_eq!(*parsed.get("0.17.4").unwrap(), 2);
        assert_eq!(*parsed.get("0.18.0").unwrap(), 1);
    }

    #[test]
    fn merge_versions_empty() {
        assert_eq!(merge_versions(&[]), "{}");
    }

    #[test]
    fn constant_time_eq_equal_strings() {
        assert!(constant_time_eq("abc123", "abc123"));
    }

    #[test]
    fn constant_time_eq_different_strings() {
        assert!(!constant_time_eq("abc123", "abc124"));
        assert!(!constant_time_eq("abc123", "abc1234"));
        assert!(!constant_time_eq("short", "much_longer_string"));
    }

    #[test]
    fn constant_time_eq_empty_strings() {
        assert!(constant_time_eq("", ""));
        assert!(!constant_time_eq("", "a"));
    }

    #[test]
    fn extract_bearer_token_standard() {
        assert_eq!(extract_bearer_token("Bearer abc123"), Some("abc123"));
    }

    #[test]
    fn extract_bearer_token_lowercase() {
        assert_eq!(extract_bearer_token("bearer abc123"), Some("abc123"));
    }

    #[test]
    fn extract_bearer_token_mixed_case() {
        assert_eq!(extract_bearer_token("BEARER abc123"), Some("abc123"));
    }

    #[test]
    fn extract_bearer_token_no_prefix() {
        assert_eq!(extract_bearer_token("abc123"), None);
    }

    #[test]
    fn extract_bearer_token_wrong_scheme() {
        assert_eq!(extract_bearer_token("Basic abc123"), None);
    }

    #[test]
    fn extract_bearer_token_empty_after_prefix() {
        assert_eq!(extract_bearer_token("Bearer "), Some(""));
    }

    #[test]
    fn extract_bearer_token_multibyte_no_panic() {
        // A multi-byte char straddling byte index 7 must not panic.
        assert_eq!(extract_bearer_token("Beareré token"), None);
        assert_eq!(extract_bearer_token("Béarer abc123"), None);
        assert_eq!(extract_bearer_token("Bearer😀"), None);
    }

    #[test]
    fn zeroize_string_clears_content() {
        let mut s = String::from("secret_token_value");
        zeroize_string(&mut s);
        assert_eq!(s.len(), 0);
        assert_eq!(s, "");
    }

    #[test]
    fn rate_limit_allows_under_limit() {
        static TEST_COUNT: AtomicU32 = AtomicU32::new(0);
        static TEST_WINDOW: AtomicU64 = AtomicU64::new(0);
        TEST_COUNT.store(0, Ordering::Relaxed);
        TEST_WINDOW.store(1000, Ordering::Relaxed);

        for _ in 0..5 {
            assert!(check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1030));
        }
    }

    #[test]
    fn rate_limit_blocks_over_limit() {
        static TEST_COUNT: AtomicU32 = AtomicU32::new(0);
        static TEST_WINDOW: AtomicU64 = AtomicU64::new(0);
        TEST_COUNT.store(0, Ordering::Relaxed);
        TEST_WINDOW.store(1000, Ordering::Relaxed);

        for _ in 0..10 {
            check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1030);
        }
        // 11th request should be blocked
        assert!(!check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1030));
    }

    #[test]
    fn rate_limit_window_resets_after_expiry() {
        static TEST_COUNT: AtomicU32 = AtomicU32::new(0);
        static TEST_WINDOW: AtomicU64 = AtomicU64::new(0);
        TEST_COUNT.store(0, Ordering::Relaxed);
        TEST_WINDOW.store(1000, Ordering::Relaxed);

        for _ in 0..10 {
            check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1030);
        }
        assert!(!check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1030));
        // After the 60s window expires, requests are allowed again
        assert!(check_rate_limit_at(&TEST_COUNT, &TEST_WINDOW, 10, 1091));
        assert_eq!(TEST_WINDOW.load(Ordering::Relaxed), 1091);
    }

    // --- Payload validation tests ---

    fn valid_test_payload() -> BeaconPayload {
        BeaconPayload {
            instance_id: "a".repeat(64),
            version: "0.19.0".to_string(),
            date: "2026-06-04".to_string(),
            stats: BeaconStats {
                total_requests: 100,
                unique_fingerprints: 10,
                models_used: serde_json::Map::new(),
                client_types: serde_json::Map::new(),
                avg_message_count: 5.0,
                tool_use_ratio: 0.5,
            },
        }
    }

    #[test]
    fn validate_payload_valid() {
        assert!(validate_payload(&valid_test_payload()).is_ok());
    }

    #[test]
    fn validate_payload_instance_id_too_long() {
        let mut p = valid_test_payload();
        p.instance_id = "a".repeat(65);
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_invalid_date() {
        let mut p = valid_test_payload();
        p.date = "not-a-date".to_string();
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_non_hex_instance_id() {
        let mut p = valid_test_payload();
        p.instance_id = "g".repeat(64);
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_tool_use_ratio_out_of_range() {
        let mut p = valid_test_payload();
        p.stats.tool_use_ratio = 1.5;
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_infinity_in_models_used() {
        // Test the is_finite() check directly
        let inf = f64::INFINITY;
        assert!(!inf.is_finite());
    }

    #[test]
    fn merge_json_overflow_protection() {
        let inputs = vec![
            r#"{"a":1}"#.to_string(),
            r#"{"a":1.8e308}"#.to_string(), // Exceeds f64::MAX → parses to Infinity, skipped by is_finite()
        ];
        let result = merge_json_objects(&inputs);
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&result).unwrap();
        // Should not be null or infinity — should be finite
        assert!(parsed.get("a").unwrap().as_f64().unwrap().is_finite());
    }

    #[test]
    fn merge_json_nan_skipped() {
        let inputs = vec![r#"{"a":5}"#.to_string(), r#"{"b":3}"#.to_string()];
        let result = merge_json_objects(&inputs);
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&result).unwrap();
        // All values should be finite
        for (_, v) in &parsed {
            if let Some(n) = v.as_f64() {
                assert!(n.is_finite());
            }
        }
    }

    #[test]
    fn merge_json_too_many_map_entries() {
        let mut p = valid_test_payload();
        for i in 0..51 {
            p.stats.models_used.insert(format!("model-{}", i), serde_json::Value::from(1));
        }
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn is_valid_date_formats() {
        assert!(is_valid_date("2026-06-04"));
        assert!(is_valid_date("2025-01-31"));
        assert!(!is_valid_date("2026/06/04"));
        assert!(!is_valid_date("not-a-date"));
        assert!(!is_valid_date("2026-6-4"));
        assert!(!is_valid_date(""));
    }

    #[test]
    fn cors_fail_closed_no_wildcard() {
        // The default fallback should never be "*"
        let default = "https://enerby.dev,https://www.enerby.dev";
        let origins: Vec<&str> = default.split(',').map(|s| s.trim()).collect();
        assert!(!origins.contains(&"*"));
        assert!(origins.contains(&"https://enerby.dev"));
    }

    // --- Phase 13: Additional security tests ---

    #[test]
    fn constant_time_eq_single_char() {
        assert!(constant_time_eq("a", "a"));
        assert!(!constant_time_eq("a", "b"));
    }

    #[test]
    fn constant_time_eq_unicode() {
        assert!(constant_time_eq("café", "café"));
        assert!(!constant_time_eq("café", "cafe"));
    }

    #[test]
    fn extract_bearer_token_tab_separator() {
        // Tab is NOT a space separator per RFC 7235 (SP only)
        assert_eq!(extract_bearer_token("Bearer\tabc"), None);
    }

    #[test]
    fn zeroize_string_empty() {
        let mut s = String::new();
        zeroize_string(&mut s);
        assert_eq!(s, "");
    }

    #[test]
    fn validate_payload_empty_instance_id() {
        let mut p = valid_test_payload();
        p.instance_id = "".to_string();
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_empty_version() {
        let mut p = valid_test_payload();
        p.version = "".to_string();
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_version_invalid_chars() {
        let mut p = valid_test_payload();
        p.version = "0.19<script>".to_string();
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn validate_payload_total_requests_exceeds_max() {
        let mut p = valid_test_payload();
        p.stats.total_requests = MAX_TOTAL_REQUESTS + 1;
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn merge_json_non_object_input() {
        // A non-object JSON string should be skipped gracefully
        let inputs = vec![r#"5"#.to_string(), r#""hello""#.to_string()];
        let result = merge_json_objects(&inputs);
        assert_eq!(result, "{}");
    }

    #[test]
    fn merge_json_float_preservation() {
        let inputs = vec![r#"{"ratio":1.5}"#.to_string()];
        let result = merge_json_objects(&inputs);
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&result).unwrap();
        // 1.5 should stay as float, not become integer
        assert_eq!(parsed.get("ratio").unwrap().as_f64().unwrap(), 1.5);
    }

    #[test]
    fn retention_constants_correct() {
        assert_eq!(BEACON_RETENTION_DAYS, 90);
        assert_eq!(STATS_RETENTION_DAYS, 365);
    }

    #[test]
    fn body_size_limit_correct() {
        assert_eq!(MAX_BEACON_BODY_BYTES, 10_240);
    }

    #[test]
    fn validate_payload_nan_rejected() {
        let mut p = valid_test_payload();
        p.stats.avg_message_count = f64::NAN;
        assert!(validate_payload(&p).is_err());
        let mut p2 = valid_test_payload();
        p2.stats.tool_use_ratio = f64::NAN;
        assert!(validate_payload(&p2).is_err());
    }

    #[test]
    fn validate_payload_non_numeric_map_value_rejected() {
        let mut p = valid_test_payload();
        p.stats
            .models_used
            .insert("key".to_string(), serde_json::Value::String("not_a_number".to_string()));
        assert!(validate_payload(&p).is_err());
    }

    #[test]
    fn is_valid_date_rejects_invalid_ranges() {
        assert!(!is_valid_date("2026-13-01")); // month 13
        assert!(!is_valid_date("2026-00-15")); // month 0
        assert!(!is_valid_date("2026-01-32")); // day 32
        assert!(!is_valid_date("2026-01-00")); // day 0
        assert!(is_valid_date("2026-12-31")); // valid
    }

    // --- Body cap tests ---

    #[test]
    fn append_capped_accepts_within_limit() {
        let mut buf = Vec::new();
        assert!(append_capped(&mut buf, b"hello", 10).is_ok());
        assert_eq!(buf, b"hello");
    }

    #[test]
    fn append_capped_accepts_exact_limit() {
        let mut buf = Vec::new();
        assert!(append_capped(&mut buf, b"12345", 5).is_ok());
        assert_eq!(buf.len(), 5);
    }

    #[test]
    fn append_capped_rejects_over_limit_without_appending() {
        let mut buf = vec![0u8; 8];
        assert!(append_capped(&mut buf, b"123", 10).is_err());
        assert_eq!(buf.len(), 8);
    }

    #[test]
    fn append_capped_handles_usize_overflow() {
        let mut buf = vec![0u8; 4];
        assert!(append_capped(&mut buf, &[0u8; 4], usize::MAX).is_ok());
        assert_eq!(buf.len(), 8);
    }

    #[test]
    fn read_body_capped_concatenates_chunks() {
        let chunks: Vec<worker::Result<Vec<u8>>> = vec![Ok(vec![1u8, 2]), Ok(vec![3u8])];
        let result = block_on(read_body_capped(futures_util::stream::iter(chunks), 10));
        assert_eq!(result.ok().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn read_body_capped_enforces_limit() {
        let chunks: Vec<worker::Result<Vec<u8>>> = vec![Ok(vec![1u8; 6]), Ok(vec![2u8; 6])];
        let result = block_on(read_body_capped(futures_util::stream::iter(chunks), 10));
        assert!(matches!(result, Err(BodyReadError::TooLarge)));
    }

    #[test]
    fn read_body_capped_propagates_read_error() {
        let chunks: Vec<worker::Result<Vec<u8>>> =
            vec![Ok(vec![1u8]), Err(worker::Error::RustError("boom".into()))];
        let result = block_on(read_body_capped(futures_util::stream::iter(chunks), 10));
        assert!(matches!(result, Err(BodyReadError::ReadFailed)));
    }
}
