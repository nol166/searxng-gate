use crate::cache::{CacheEntry, SearchMatch};
use crate::ratelimit::Decision;
use crate::AppState;
use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use http::header::{
    HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST,
    LOCATION, REFERER, SET_COOKIE, USER_AGENT,
};
use http::{HeaderMap, Method, StatusCode, Uri};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedQuery {
    pub cache_key: String,
    pub raw_query: String,
    pub format: String,
    pub time_range: String,
}

/// Normalize a query and retain the metadata needed for caching and FTS.
pub fn normalize_query(raw_query: &str) -> NormalizedQuery {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let original_q = pairs
        .iter()
        .find(|(key, _)| key == "q")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let format = pairs
        .iter()
        .find(|(key, _)| key == "format")
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| "html".to_string());
    let time_range = pairs
        .iter()
        .find(|(key, _)| key == "time_range")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();

    for (key, value) in &mut pairs {
        if key == "q" {
            *value = value
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
        }
    }
    pairs.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &pairs {
        serializer.append_pair(key, value);
    }
    NormalizedQuery {
        cache_key: serializer.finish(),
        raw_query: original_q,
        format,
        time_range,
    }
}

/// Return only the canonical query string for callers that do not need metadata.
pub fn normalize_cache_key(raw_query: &str) -> String {
    normalize_query(raw_query).cache_key
}

pub async fn search(State(state): State<AppState>, request: axum::extract::Request) -> Response {
    let (parts, _body) = request.into_parts();
    let client_ip = client_ip(
        &parts.headers,
        parts.extensions.get::<ConnectInfo<SocketAddr>>(),
    );
    let original_query = parts.uri.query().unwrap_or("").to_string();
    let normalized = normalize_query(&original_query);
    let now = (state.clock)();
    let cached = match state.cache.lookup(&normalized.cache_key, now) {
        Ok(entry) => entry,
        Err(error) => {
            tracing::warn!(%error, "cache lookup failed");
            None
        }
    };

    if let Some(entry) = cached.as_ref() {
        if now < entry.expires_at {
            tracing::info!(
                event = "HIT",
                query = %normalized.raw_query,
                age_secs = now.saturating_sub(entry.created_at).max(0),
                hits = entry.hit_count,
                "cache hit"
            );
            return cached_response(entry, now, "HIT");
        }
    }

    match state.rate_limiter.check_search(client_ip) {
        Decision::Allow => {}
        Decision::Delay(delay) => tokio::time::sleep(delay).await,
        Decision::Reject => {
            let status = StatusCode::TOO_MANY_REQUESTS;
            let reason = "rate limited";
            tracing::info!(
                event = "BYPASS",
                query = %normalized.raw_query,
                status = status.as_u16(),
                reason = reason,
                "cache bypass"
            );
            return text_response(status, "Too Many Requests", Some("BYPASS"), None);
        }
    }

    let url = upstream_url(&state.config.upstream_url, "/search", Some(&original_query));
    let headers = search_headers(&parts.headers, client_ip);
    let started = std::time::Instant::now();
    let upstream = fetch_upstream(&state, Method::GET, url, headers, Vec::new()).await;
    handle_search_upstream(state, normalized, cached, started, upstream).await
}

async fn handle_search_upstream(
    state: AppState,
    normalized: NormalizedQuery,
    cached: Option<CacheEntry>,
    started: std::time::Instant,
    upstream: Result<UpstreamResponse, UpstreamError>,
) -> Response {
    match upstream {
        Ok(response) if response.status == StatusCode::OK => {
            state.cache.record_miss();
            let stored_at = (state.clock)();
            let ttl = state.config.ttl_for_time_range(&normalized.time_range);
            let entry = CacheEntry {
                cache_key: normalized.cache_key,
                raw_query: normalized.raw_query,
                format: normalized.format,
                time_range: normalized.time_range,
                content_type: response
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string()),
                body: response.body.clone(),
                created_at: stored_at,
                expires_at: stored_at.saturating_add(ttl),
                last_hit_at: None,
                hit_count: 0,
            };
            if let Err(error) = state.cache.put(&entry, state.config.cache_max_entries) {
                tracing::warn!(%error, "could not store cache entry");
            } else {
                tracing::info!(
                    event = "MISS",
                    query = %entry.raw_query,
                    format = %entry.format,
                    ttl_secs = ttl,
                    bytes = entry.body.len(),
                    latency_ms = started.elapsed().as_millis() as u64,
                    "cache miss"
                );
            }
            let mut result = bytes_response(
                StatusCode::OK,
                response.content_type.as_deref(),
                response.body,
            );
            add_cache_headers(&mut result, "MISS", None);
            result
        }
        Ok(response) => {
            let status = response.status;
            let reason = status.as_str();
            if is_stale_status(status) {
                if let Some(response) = stale_response(&state, cached, "STALE", reason) {
                    return response;
                }
            }
            tracing::info!(
                event = "BYPASS",
                query = %normalized.raw_query,
                status = status.as_u16(),
                reason = reason,
                "cache bypass"
            );
            let mut result =
                bytes_response(status, response.content_type.as_deref(), response.body);
            add_cache_headers(&mut result, "BYPASS", None);
            result
        }
        Err(error) => {
            let (status, reason) = match error {
                UpstreamError::Timeout => (StatusCode::GATEWAY_TIMEOUT, "upstream timeout"),
                UpstreamError::Connect => (StatusCode::BAD_GATEWAY, "upstream connect error"),
                UpstreamError::Other => (StatusCode::BAD_GATEWAY, "upstream request error"),
            };
            if let Some(response) = stale_response(&state, cached, "STALE", reason) {
                return response;
            }
            tracing::info!(
                event = "BYPASS",
                query = %normalized.raw_query,
                status = status.as_u16(),
                reason = reason,
                "cache bypass"
            );
            text_response(status, reason, Some("BYPASS"), None)
        }
    }
}

fn stale_response(
    state: &AppState,
    cached: Option<CacheEntry>,
    cache_status: &str,
    reason: &str,
) -> Option<Response> {
    let entry = cached?;
    let now = (state.clock)();
    if now < entry.expires_at {
        return None;
    }
    let stale_age = now.saturating_sub(entry.expires_at);
    if stale_age > state.config.cache_stale_max_secs {
        return None;
    }
    state.cache.record_stale_serve();
    tracing::info!(
        event = "STALE",
        query = %entry.raw_query,
        age_secs = now.saturating_sub(entry.created_at).max(0),
        reason = reason,
        "cache stale"
    );
    Some(cached_response(&entry, now, cache_status))
}

pub async fn autocompleter(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let client_ip = client_ip(
        &parts.headers,
        parts.extensions.get::<ConnectInfo<SocketAddr>>(),
    );
    match state.rate_limiter.check_suggest(client_ip) {
        Decision::Allow => {}
        Decision::Delay(delay) => tokio::time::sleep(delay).await,
        Decision::Reject => {
            return text_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Too Many Requests",
                None,
                None,
            );
        }
    }
    let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body.to_vec(),
        Err(_) => {
            return text_response(StatusCode::BAD_REQUEST, "invalid request body", None, None);
        }
    };
    let url = upstream_url(
        &state.config.upstream_url,
        parts.uri.path(),
        parts.uri.query(),
    );
    let headers = transparent_headers(&parts.headers, client_ip);
    match fetch_upstream(&state, parts.method.clone(), url, headers, body).await {
        Ok(response) => upstream_response(response),
        Err(error) => upstream_error_response(error),
    }
}

pub async fn cache_stats(State(state): State<AppState>) -> Response {
    let now = (state.clock)();
    match state.cache.stats(now) {
        Ok(stats) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "entries": stats.entries,
                "hits": stats.hits,
                "misses": stats.misses,
                "stale_serves": stats.stale_serves,
                "db_size_bytes": stats.db_size_bytes,
                "oldest_entry_age_secs": stats.oldest_entry_age_secs,
            }),
        ),
        Err(error) => {
            tracing::warn!(%error, "cache stats failed");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "cache stats unavailable"}),
            )
        }
    }
}

pub async fn cache_search(State(state): State<AppState>, uri: Uri) -> Response {
    let mut query = String::new();
    let mut limit = 10usize;
    for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match key.as_ref() {
            "q" => query = value.into_owned(),
            "limit" => {
                limit = value.parse::<i64>().ok().unwrap_or(10).clamp(1, 50) as usize;
            }
            _ => {}
        }
    }
    match state.cache.search(&query, limit) {
        Ok(matches) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "query": query,
                "matches": matches.into_iter().map(search_match_json).collect::<Vec<_>>(),
            }),
        ),
        Err(error) => {
            // FTS5 reports malformed MATCH expressions as SQLite errors. They
            // are client input errors, not server failures.
            tracing::debug!(%error, "invalid FTS5 search query");
            json_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "invalid search query"}),
            )
        }
    }
}

fn search_match_json(item: SearchMatch) -> serde_json::Value {
    serde_json::json!({
        "cache_key": item.cache_key,
        "raw_query": item.raw_query,
        "created_at": item.created_at,
        "hit_count": item.hit_count,
        "titles": item.titles,
        "snippets": item.snippets,
        "urls": item.urls,
    })
}

pub async fn healthz() -> Response {
    json_response(StatusCode::OK, serde_json::json!({"status": "ok"}))
}

pub async fn search_route(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        search(State(state), request).await
    } else {
        fallback(State(state), request).await
    }
}

pub async fn autocompleter_route(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        autocompleter(State(state), request).await
    } else {
        fallback(State(state), request).await
    }
}

pub async fn cache_stats_route(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        cache_stats(State(state)).await
    } else {
        fallback(State(state), request).await
    }
}

pub async fn cache_search_route(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        cache_search(State(state), request.uri().clone()).await
    } else {
        fallback(State(state), request).await
    }
}

pub async fn healthz_route(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        healthz().await
    } else {
        fallback(State(state), request).await
    }
}

pub async fn fallback(State(state): State<AppState>, request: axum::extract::Request) -> Response {
    let (parts, body) = request.into_parts();
    let client_ip = client_ip(
        &parts.headers,
        parts.extensions.get::<ConnectInfo<SocketAddr>>(),
    );
    let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body.to_vec(),
        Err(_) => {
            return text_response(StatusCode::BAD_REQUEST, "invalid request body", None, None);
        }
    };
    let url = upstream_url(
        &state.config.upstream_url,
        parts.uri.path(),
        parts.uri.query(),
    );
    let headers = transparent_headers(&parts.headers, client_ip);
    match fetch_upstream(&state, parts.method.clone(), url, headers, body).await {
        Ok(response) => upstream_response(response),
        Err(error) => upstream_error_response(error),
    }
}

#[derive(Debug)]
struct UpstreamResponse {
    status: StatusCode,
    content_type: Option<String>,
    passthrough_headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Debug)]
enum UpstreamError {
    Timeout,
    Connect,
    Other,
}

async fn fetch_upstream(
    state: &AppState,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Result<UpstreamResponse, UpstreamError> {
    let method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|_| UpstreamError::Other)?;
    let mut builder = state.client.request(method, url).body(body);
    for (name, value) in headers.iter() {
        builder = builder.header(name.clone(), value.clone());
    }
    let request = async move {
        let response = builder.send().await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut passthrough_headers = HeaderMap::new();
        for header_name in [LOCATION, SET_COOKIE, CACHE_CONTROL] {
            for value in response.headers().get_all(&header_name) {
                passthrough_headers.append(header_name.clone(), value.clone());
            }
        }
        let body = response.bytes().await?.to_vec();
        Ok::<UpstreamResponse, reqwest::Error>(UpstreamResponse {
            status,
            content_type,
            passthrough_headers,
            body,
        })
    };
    let timeout = Duration::from_secs(state.config.upstream_timeout_secs);
    match tokio::time::timeout(timeout, request).await {
        Err(_) => Err(UpstreamError::Timeout),
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) if error.is_timeout() => Err(UpstreamError::Timeout),
        Ok(Err(error)) if error.is_connect() => Err(UpstreamError::Connect),
        Ok(Err(error)) => {
            tracing::debug!(%error, "upstream request failed");
            Err(UpstreamError::Other)
        }
    }
}

fn upstream_response(response: UpstreamResponse) -> Response {
    let mut result = bytes_response(
        response.status,
        response.content_type.as_deref(),
        response.body,
    );
    for (name, value) in response.passthrough_headers.iter() {
        result.headers_mut().append(name.clone(), value.clone());
    }
    result
}

fn upstream_error_response(error: UpstreamError) -> Response {
    let status = match error {
        UpstreamError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        UpstreamError::Connect | UpstreamError::Other => StatusCode::BAD_GATEWAY,
    };
    let message = match error {
        UpstreamError::Timeout => "upstream timeout",
        UpstreamError::Connect => "upstream connect error",
        UpstreamError::Other => "upstream request error",
    };
    text_response(status, message, None, None)
}

fn cached_response(entry: &CacheEntry, now: i64, cache_status: &str) -> Response {
    let age = now.saturating_sub(entry.created_at).max(0);
    let mut response = bytes_response(
        StatusCode::OK,
        Some(&entry.content_type),
        entry.body.clone(),
    );
    add_cache_headers(&mut response, cache_status, Some(age));
    response
}

fn bytes_response(status: StatusCode, content_type: Option<&str>, body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        if let Ok(value) = HeaderValue::from_str(content_type) {
            response.headers_mut().insert(CONTENT_TYPE, value);
        }
    }
    response
}

fn text_response(
    status: StatusCode,
    text: &str,
    cache_status: Option<&str>,
    age: Option<i64>,
) -> Response {
    let mut response = bytes_response(
        status,
        Some("text/plain; charset=utf-8"),
        text.as_bytes().to_vec(),
    );
    if let Some(cache_status) = cache_status {
        add_cache_headers(&mut response, cache_status, age);
    }
    response
}

fn add_cache_headers(response: &mut Response, status: &str, age: Option<i64>) {
    if let Ok(value) = HeaderValue::from_str(status) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-cache-status"), value);
    }
    if let Some(age) = age {
        if let Ok(value) = HeaderValue::from_str(&age.to_string()) {
            response
                .headers_mut()
                .insert(HeaderName::from_static("x-cache-age"), value);
        }
    }
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut response = Json(value).into_response();
    *response.status_mut() = status;
    response
}

fn client_ip(headers: &HeaderMap, connect_info: Option<&ConnectInfo<SocketAddr>>) -> IpAddr {
    if let Some(ip) = headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<IpAddr>().ok())
    {
        return ip;
    }
    if let Some(ip) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
    {
        return ip;
    }
    connect_info
        .map(|info| info.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

fn search_headers(incoming: &HeaderMap, client_ip: IpAddr) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(host) = incoming.get(HOST) {
        headers.insert(HOST, host.clone());
    }
    if let Some(value) = incoming.get("x-real-ip").filter(|value| {
        value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .is_some()
    }) {
        headers.insert("x-real-ip", value.clone());
    } else if let Ok(value) = HeaderValue::from_str(&client_ip.to_string()) {
        headers.insert("x-real-ip", value);
    }
    if let Some(forwarded) = incoming.get("x-forwarded-for") {
        headers.insert("x-forwarded-for", forwarded.clone());
    } else if let Ok(value) = HeaderValue::from_str(&client_ip.to_string()) {
        headers.insert("x-forwarded-for", value);
    }
    if let Some(accept) = incoming.get(ACCEPT) {
        headers.insert(ACCEPT, accept.clone());
    }
    headers
}

fn transparent_headers(incoming: &HeaderMap, client_ip: IpAddr) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in [
        CONTENT_TYPE,
        ACCEPT,
        ACCEPT_LANGUAGE,
        USER_AGENT,
        HOST,
        COOKIE,
        REFERER,
    ] {
        if let Some(value) = incoming.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    if let Some(value) = incoming.get("x-real-ip").filter(|value| {
        value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .is_some()
    }) {
        headers.insert("x-real-ip", value.clone());
    } else if let Ok(value) = HeaderValue::from_str(&client_ip.to_string()) {
        headers.insert("x-real-ip", value);
    }
    if let Some(forwarded) = incoming.get("x-forwarded-for") {
        headers.insert("x-forwarded-for", forwarded.clone());
    } else if let Ok(value) = HeaderValue::from_str(&client_ip.to_string()) {
        headers.insert("x-forwarded-for", value);
    }
    headers
}

fn upstream_url(base: &str, path: &str, query: Option<&str>) -> String {
    let base = base.trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let mut url = format!("{base}{path}");
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        url.push('?');
        url.push_str(query);
    }
    url
}

fn is_stale_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_sorts_and_normalizes_q() {
        assert_eq!(
            normalize_cache_key("time_range=day&q=Rust++SQLite&format=json"),
            "format=json&q=rust+sqlite&time_range=day"
        );
        let normalized = normalize_query("q=%20Rust%20%20SQLite%20");
        assert_eq!(normalized.raw_query, " Rust  SQLite ");
        assert_eq!(normalized.cache_key, "q=rust+sqlite");
        assert_eq!(normalized.format, "html");
    }
}
