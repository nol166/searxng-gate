use std::env;
use std::str::FromStr;

/// Runtime configuration. Values are read once at startup.
#[derive(Clone, Debug)]
pub struct Config {
    pub listen_addr: String,
    pub upstream_url: String,
    pub cache_db_path: String,
    pub cache_ttl_default_secs: i64,
    pub cache_ttl_day_secs: i64,
    pub cache_ttl_week_secs: i64,
    pub cache_ttl_month_secs: i64,
    pub cache_ttl_year_secs: i64,
    pub cache_max_entries: usize,
    pub cache_stale_max_secs: i64,
    pub upstream_timeout_secs: u64,
    pub search_rate_per_min: u32,
    pub search_burst: u32,
    pub suggest_rate_per_min: u32,
    pub suggest_burst: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:8080".to_string(),
            upstream_url: "http://searxng:8080".to_string(),
            cache_db_path: "/data/cache.db".to_string(),
            cache_ttl_default_secs: 3600,
            cache_ttl_day_secs: 600,
            cache_ttl_week_secs: 1800,
            cache_ttl_month_secs: 3600,
            cache_ttl_year_secs: 7200,
            cache_max_entries: 10_000,
            cache_stale_max_secs: 86_400,
            upstream_timeout_secs: 28,
            search_rate_per_min: 20,
            search_burst: 8,
            suggest_rate_per_min: 60,
            suggest_burst: 20,
        }
    }
}

impl Config {
    /// Read configuration from the environment, retaining defaults for missing
    /// or invalid values.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        Self {
            listen_addr: env::var("LISTEN_ADDR").unwrap_or(defaults.listen_addr),
            upstream_url: env::var("UPSTREAM_URL").unwrap_or(defaults.upstream_url),
            cache_db_path: env::var("CACHE_DB_PATH").unwrap_or(defaults.cache_db_path),
            cache_ttl_default_secs: env_number(
                "CACHE_TTL_DEFAULT_SECS",
                defaults.cache_ttl_default_secs,
            ),
            cache_ttl_day_secs: env_number("CACHE_TTL_DAY_SECS", defaults.cache_ttl_day_secs),
            cache_ttl_week_secs: env_number("CACHE_TTL_WEEK_SECS", defaults.cache_ttl_week_secs),
            cache_ttl_month_secs: env_number("CACHE_TTL_MONTH_SECS", defaults.cache_ttl_month_secs),
            cache_ttl_year_secs: env_number("CACHE_TTL_YEAR_SECS", defaults.cache_ttl_year_secs),
            cache_max_entries: env_number("CACHE_MAX_ENTRIES", defaults.cache_max_entries),
            cache_stale_max_secs: env_number("CACHE_STALE_MAX_SECS", defaults.cache_stale_max_secs),
            upstream_timeout_secs: env_number(
                "UPSTREAM_TIMEOUT_SECS",
                defaults.upstream_timeout_secs,
            ),
            search_rate_per_min: env_number("SEARCH_RATE_PER_MIN", defaults.search_rate_per_min),
            search_burst: env_number("SEARCH_BURST", defaults.search_burst),
            suggest_rate_per_min: env_number("SUGGEST_RATE_PER_MIN", defaults.suggest_rate_per_min),
            suggest_burst: env_number("SUGGEST_BURST", defaults.suggest_burst),
        }
    }

    pub fn ttl_for_time_range(&self, time_range: &str) -> i64 {
        match time_range {
            "day" => self.cache_ttl_day_secs,
            "week" => self.cache_ttl_week_secs,
            "month" => self.cache_ttl_month_secs,
            "year" => self.cache_ttl_year_secs,
            _ => self.cache_ttl_default_secs,
        }
    }
}

fn env_number<T>(name: &str, default: T) -> T
where
    T: FromStr,
{
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<T>().ok())
        .unwrap_or(default)
}
