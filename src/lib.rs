pub mod cache;
pub mod config;
pub mod proxy;
pub mod ratelimit;

use axum::routing::any;
use axum::Router;
use cache::Cache;
use config::Config;
use ratelimit::{RateClock, RateLimiter};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Injectable whole-second clock used for cache timestamps and expiry.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub cache: Arc<Cache>,
    pub rate_limiter: Arc<RateLimiter>,
    pub client: reqwest::Client,
    pub clock: Clock,
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

impl AppState {
    pub fn new(config: Config, cache: Cache, clock: Clock) -> Self {
        let rate_clock: RateClock = {
            let clock = clock.clone();
            Arc::new(move || clock() as f64)
        };
        let rate_limiter = RateLimiter::new(
            config.search_rate_per_min,
            config.search_burst,
            config.suggest_rate_per_min,
            config.suggest_burst,
            rate_clock,
        );
        Self {
            config,
            cache: Arc::new(cache),
            rate_limiter: Arc::new(rate_limiter),
            client: build_http_client(),
            clock,
        }
    }

    pub fn with_shared_cache(config: Config, cache: Arc<Cache>, clock: Clock) -> Self {
        let rate_clock: RateClock = {
            let clock = clock.clone();
            Arc::new(move || clock() as f64)
        };
        let rate_limiter = RateLimiter::new(
            config.search_rate_per_min,
            config.search_burst,
            config.suggest_rate_per_min,
            config.suggest_burst,
            rate_clock,
        );
        Self {
            config,
            cache,
            rate_limiter: Arc::new(rate_limiter),
            client: build_http_client(),
            clock,
        }
    }
}

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    })
}

/// Build the HTTP application. Client connection information is read from
/// request extensions when present, so this router also works in in-process
/// tests without a `ConnectInfo` extension.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/search", any(proxy::search_route))
        .route("/autocompleter", any(proxy::autocompleter_route))
        .route("/cache/stats", any(proxy::cache_stats_route))
        .route("/cache/search", any(proxy::cache_search_route))
        .route("/healthz", any(proxy::healthz_route))
        .fallback(any(proxy::fallback))
        .with_state(state)
}
