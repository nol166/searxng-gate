use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use http::header::{HeaderValue, CONTENT_TYPE, LOCATION, SET_COOKIE};
use http::{Method, StatusCode};
use searxng_gate::cache::Cache;
use searxng_gate::config::Config;
use searxng_gate::{build_router, AppState};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::task::JoinHandle;

struct TestServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl TestServer {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_server(router: Router) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router.into_make_service()).await {
            eprintln!("test server stopped: {error}");
        }
    });
    TestServer { addr, task }
}

struct Harness {
    _temp: TempDir,
    _upstream: TestServer,
    gate: TestServer,
    clock: Arc<AtomicI64>,
}

async fn harness<F>(upstream: Router, configure: F) -> Harness
where
    F: FnOnce(&mut Config),
{
    let upstream_server = spawn_server(upstream).await;
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(AtomicI64::new(1_000));
    let mut config = Config {
        upstream_url: upstream_server.url(),
        cache_db_path: temp.path().join("cache.db").to_string_lossy().into_owned(),
        upstream_timeout_secs: 1,
        // Keep most tests away from the limiter; the limiter test overrides this.
        search_rate_per_min: 6_000,
        search_burst: 100,
        suggest_rate_per_min: 6_000,
        suggest_burst: 100,
        ..Config::default()
    };
    configure(&mut config);
    let cache = Cache::open(&config.cache_db_path).unwrap();
    let state_clock = clock.clone();
    let state = AppState::new(
        config,
        cache,
        Arc::new(move || state_clock.load(Ordering::SeqCst)),
    );
    let gate = spawn_server(build_router(state)).await;
    Harness {
        _temp: temp,
        _upstream: upstream_server,
        gate,
        clock,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn cache_status(response: &reqwest::Response) -> &str {
    response
        .headers()
        .get("x-cache-status")
        .and_then(|value| value.to_str().ok())
        .unwrap()
}

async fn json_body(response: reqwest::Response) -> serde_json::Value {
    let text = response.text().await.unwrap();
    serde_json::from_str(&text).unwrap()
}

#[derive(Clone)]
struct MockState {
    search_hits: Arc<AtomicUsize>,
    fallback_hits: Arc<AtomicUsize>,
    search_status: StatusCode,
    search_body: String,
    search_content_type: String,
    fail_on_request: Option<usize>,
}

async fn mock_search(State(state): State<MockState>) -> Response {
    let request_number = state.search_hits.fetch_add(1, Ordering::SeqCst) + 1;
    let status = if state.fail_on_request == Some(request_number) {
        StatusCode::BAD_GATEWAY
    } else {
        state.search_status
    };
    mock_response(
        status,
        state.search_body.clone(),
        &state.search_content_type,
    )
}

async fn mock_search_route(
    State(state): State<MockState>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == Method::GET {
        mock_search(State(state)).await
    } else {
        mock_fallback(State(state), request).await
    }
}

async fn mock_fallback(
    State(state): State<MockState>,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    state.fallback_hits.fetch_add(1, Ordering::SeqCst);
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let echo = format!(
        "method={} path={} query={} content_type={} body={}",
        parts.method,
        parts.uri.path(),
        parts.uri.query().unwrap_or(""),
        content_type,
        String::from_utf8_lossy(&body)
    );
    mock_response(StatusCode::OK, echo, "text/plain")
}

fn mock_response(status: StatusCode, body: String, content_type: &str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_str(content_type).unwrap());
    response
}

fn mock_router(
    search_status: StatusCode,
    search_body: &str,
    fail_on_request: Option<usize>,
) -> (Router, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let search_hits = Arc::new(AtomicUsize::new(0));
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let content_type = if search_body.trim_start().starts_with('{') {
        "application/json"
    } else {
        "text/plain"
    };
    let state = MockState {
        search_hits: search_hits.clone(),
        fallback_hits: fallback_hits.clone(),
        search_status,
        search_body: search_body.to_string(),
        search_content_type: content_type.to_string(),
        fail_on_request,
    };
    let router = Router::new()
        .route("/search", any(mock_search_route))
        .fallback(any(mock_fallback))
        .with_state(state);
    (router, search_hits, fallback_hits)
}

#[tokio::test]
async fn miss_then_hit_uses_cached_body_and_age() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "from upstream", None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();

    let first = client
        .get(format!("{}/search?q=Rust", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(cache_status(&first), "MISS");
    assert_eq!(first.text().await.unwrap(), "from upstream");

    let second = client
        .get(format!("{}/search?q=Rust", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(cache_status(&second), "HIT");
    assert_eq!(second.headers().get("x-cache-age").unwrap(), "0");
    assert_eq!(second.text().await.unwrap(), "from upstream");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn normalization_shares_equivalent_queries() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "normalized", None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();

    let first = client
        .get(format!(
            "{}/search?format=json&q=Rust++SQLite&time_range=day",
            harness.gate.url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&first), "MISS");
    let second = client
        .get(format!(
            "{}/search?time_range=day&q=+rust++sqlite+&format=json",
            harness.gate.url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&second), "HIT");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn day_ttl_expires_before_default_ttl() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "ttl", None);
    let harness = harness(upstream, |config| {
        config.cache_ttl_day_secs = 10;
        config.cache_ttl_default_secs = 100;
    })
    .await;
    let client = http_client();

    for path in ["/search?q=ttl&time_range=day", "/search?q=ttl"] {
        let response = client
            .get(format!("{}{}", harness.gate.url(), path))
            .send()
            .await
            .unwrap();
        assert_eq!(cache_status(&response), "MISS");
    }
    harness.clock.store(1_011, Ordering::SeqCst);

    let day = client
        .get(format!(
            "{}/search?q=ttl&time_range=day",
            harness.gate.url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&day), "MISS");
    let default = client
        .get(format!("{}/search?q=ttl", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&default), "HIT");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn expired_entry_is_served_stale_on_upstream_502() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "cached value", Some(2));
    let harness = harness(upstream, |config| {
        config.cache_ttl_day_secs = 10;
        config.cache_stale_max_secs = 100;
    })
    .await;
    let client = http_client();
    let path = "/search?q=stale&time_range=day";

    let first = client
        .get(format!("{}{}", harness.gate.url(), path))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&first), "MISS");
    harness.clock.store(1_011, Ordering::SeqCst);
    let stale = client
        .get(format!("{}{}", harness.gate.url(), path))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::OK);
    assert_eq!(cache_status(&stale), "STALE");
    assert_eq!(stale.text().await.unwrap(), "cached value");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn non_200_upstream_responses_are_not_cached() {
    let (upstream, hits, _) = mock_router(StatusCode::SERVICE_UNAVAILABLE, "unavailable", None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();

    for _ in 0..2 {
        let response = client
            .get(format!("{}/search?q=bad", harness.gate.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(cache_status(&response), "BYPASS");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn rate_limit_rejects_and_hits_bypass_limiter() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "rate", None);
    let harness = harness(upstream, |config| {
        config.search_rate_per_min = 6_000;
        config.search_burst = 1;
    })
    .await;
    let client = http_client();

    let first = client
        .get(format!("{}/search?q=rate", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&first), "MISS");
    // A cache hit does not consult or consume the rate limiter.
    let hit = client
        .get(format!("{}/search?q=rate", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&hit), "HIT");

    let delayed = client
        .get(format!("{}/search?q=other", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&delayed), "MISS");
    let rejected = client
        .get(format!("{}/search?q=third", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(cache_status(&rejected), "BYPASS");

    let hit_after_reject = client
        .get(format!("{}/search?q=rate", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&hit_after_reject), "HIT");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stats_and_fts_search_include_malformed_query_handling() {
    let json = r#"{"results":[{"title":"Rust SQLite","url":"https://example.test/rust","content":"database index"}],"answers":["use an index"]}"#;
    let (upstream, _, _) = mock_router(StatusCode::OK, json, None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();

    let search = client
        .get(format!(
            "{}/search?format=json&q=Rust+SQLite",
            harness.gate.url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&search), "MISS");
    let hit = client
        .get(format!(
            "{}/search?format=json&q=Rust+SQLite",
            harness.gate.url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&hit), "HIT");

    let stats = json_body(
        client
            .get(format!("{}/cache/stats", harness.gate.url()))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(stats["entries"], 1);
    assert_eq!(stats["hits"], 1);
    assert_eq!(stats["misses"], 1);
    assert_eq!(stats["stale_serves"], 0);
    assert!(stats["db_size_bytes"].as_u64().unwrap() > 0);
    assert!(stats["oldest_entry_age_secs"].is_number());

    let found = json_body(
        client
            .get(format!(
                "{}/cache/search?q=rust&limit=10",
                harness.gate.url()
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(found["query"], "rust");
    assert_eq!(found["matches"].as_array().unwrap().len(), 1);
    assert_eq!(found["matches"][0]["raw_query"], "Rust SQLite");
    assert!(found["matches"][0]["titles"]
        .as_str()
        .unwrap()
        .contains("Rust SQLite"));

    let malformed = client
        .get(format!("{}/cache/search?q=%22unclosed", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let error = json_body(malformed).await;
    assert_eq!(error, serde_json::json!({"error": "invalid search query"}));
}

#[tokio::test]
async fn max_entries_prunes_the_oldest_entry() {
    let (upstream, hits, _) = mock_router(StatusCode::OK, "prune", None);
    let harness = harness(upstream, |config| config.cache_max_entries = 2).await;
    let client = http_client();

    for (index, query) in ["one", "two", "three"].into_iter().enumerate() {
        if index > 0 {
            harness.clock.fetch_add(1, Ordering::SeqCst);
        }
        let response = client
            .get(format!("{}/search?q={query}", harness.gate.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(cache_status(&response), "MISS");
    }
    let stats = json_body(
        client
            .get(format!("{}/cache/stats", harness.gate.url()))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(stats["entries"], 2);

    let evicted = client
        .get(format!("{}/search?q=one", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(cache_status(&evicted), "MISS");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn root_autocompleter_health_and_post_passthrough_work() {
    let (upstream, _, fallback_hits) = mock_router(StatusCode::OK, "unused", None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();

    let root = client
        .get(format!("{}/", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert!(root.text().await.unwrap().contains("path=/"));

    let suggest = client
        .get(format!("{}/autocompleter?q=rust", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(suggest.status(), StatusCode::OK);
    assert!(suggest
        .text()
        .await
        .unwrap()
        .contains("path=/autocompleter"));

    let health = client
        .get(format!("{}/healthz", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let health_json = json_body(health).await;
    assert_eq!(health_json, serde_json::json!({"status": "ok"}));

    let post = client
        .post(format!("{}/search?q=post", harness.gate.url()))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body("q=post")
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::OK);
    let post_body = post.text().await.unwrap();
    assert!(post_body.contains("method=POST"));
    assert!(post_body.contains("content_type=application/x-www-form-urlencoded"));
    assert!(post_body.contains("body=q=post"));
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 3);
}

async fn redirect_upstream(request: axum::extract::Request) -> Response {
    if request.uri().path() == "/preferences" {
        return mock_response(StatusCode::OK, "preferences".to_string(), "text/plain");
    }
    let mut response = mock_response(StatusCode::FOUND, "redirect".to_string(), "text/plain");
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_static("/preferences"));
    response
        .headers_mut()
        .insert(SET_COOKIE, HeaderValue::from_static("theme=dark; Path=/"));
    response
}

#[tokio::test]
async fn redirect_and_cookie_headers_pass_through_verbatim() {
    let upstream = Router::new().fallback(any(redirect_upstream));
    let harness = harness(upstream, |_| {}).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let response = client
        .get(format!("{}/redirect", harness.gate.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers().get(LOCATION).unwrap(), "/preferences");
    assert_eq!(
        response.headers().get(SET_COOKIE).unwrap(),
        "theme=dark; Path=/"
    );
}

#[tokio::test]
async fn fallback_request_body_larger_than_four_mib_is_rejected_before_upstream() {
    let (upstream, _, fallback_hits) = mock_router(StatusCode::OK, "unused", None);
    let harness = harness(upstream, |_| {}).await;
    let client = http_client();
    let body = vec![b'x'; 4 * 1024 * 1024 + 1];

    let response = client
        .post(format!("{}/submit", harness.gate.url()))
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
}
