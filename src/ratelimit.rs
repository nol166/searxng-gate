use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A clock returning seconds since an arbitrary epoch. Fractional seconds are
/// useful for deterministic tests of delay smoothing.
pub type RateClock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Delay(Duration),
    Reject,
}

#[derive(Debug, Clone)]
struct TokenState {
    rate_per_second: f64,
    burst: f64,
    tokens: f64,
    last_refill: f64,
}

impl TokenState {
    fn new(rate_per_minute: u32, burst: u32, now: f64) -> Self {
        Self {
            rate_per_second: f64::from(rate_per_minute) / 60.0,
            burst: f64::from(burst),
            tokens: f64::from(burst),
            last_refill: now,
        }
    }

    fn refill(&mut self, now: f64) {
        // A non-monotonic test/system clock must not create tokens.
        if now <= self.last_refill {
            return;
        }
        let elapsed = now - self.last_refill;
        self.last_refill = now;
        if self.rate_per_second > 0.0 {
            self.tokens = (self.tokens + elapsed * self.rate_per_second).min(self.burst);
        }
    }

    fn allow_now(&mut self) -> bool {
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Reserve a delayed token, or reject when the reserved queue would exceed
    /// the configured burst. The returned duration is measured from `now`.
    fn delay_or_reject(&mut self) -> Decision {
        if self.allow_now() {
            return Decision::Allow;
        }
        if self.rate_per_second <= 0.0 || self.burst <= 0.0 {
            return Decision::Reject;
        }

        let wait = (1.0 - self.tokens) / self.rate_per_second;
        let reserved_after = self.tokens - 1.0;
        // The small epsilon avoids rejecting an exactly-full queue because of
        // floating point round-off during refill calculations.
        if reserved_after < -self.burst - 1e-9 {
            Decision::Reject
        } else {
            self.tokens = reserved_after;
            Decision::Delay(duration_from_seconds(wait))
        }
    }
}

/// Both limiters live in one per-IP map, while retaining independent token
/// states so search traffic cannot consume autocompleter capacity.
#[derive(Debug, Clone)]
pub struct Bucket {
    search: TokenState,
    suggest: TokenState,
}

pub struct RateLimiter {
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
    search_rate_per_min: u32,
    search_burst: u32,
    suggest_rate_per_min: u32,
    suggest_burst: u32,
    clock: RateClock,
}

impl RateLimiter {
    pub fn new(
        search_rate_per_min: u32,
        search_burst: u32,
        suggest_rate_per_min: u32,
        suggest_burst: u32,
        clock: RateClock,
    ) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            search_rate_per_min,
            search_burst,
            suggest_rate_per_min,
            suggest_burst,
            clock,
        }
    }

    pub fn check_search(&self, ip: IpAddr) -> Decision {
        self.check(ip, true)
    }

    pub fn check_suggest(&self, ip: IpAddr) -> Decision {
        self.check(ip, false)
    }

    fn check(&self, ip: IpAddr, search: bool) -> Decision {
        let now = (self.clock)();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bucket = buckets.entry(ip).or_insert_with(|| Bucket {
            search: TokenState::new(self.search_rate_per_min, self.search_burst, now),
            suggest: TokenState::new(self.suggest_rate_per_min, self.suggest_burst, now),
        });
        let state = if search {
            &mut bucket.search
        } else {
            &mut bucket.suggest
        };
        state.refill(now);
        if search {
            state.delay_or_reject()
        } else if state.allow_now() {
            Decision::Allow
        } else {
            Decision::Reject
        }
    }
}

fn duration_from_seconds(seconds: f64) -> Duration {
    if !seconds.is_finite() || seconds <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn clock(value: Arc<AtomicU64>) -> RateClock {
        Arc::new(move || value.load(Ordering::SeqCst) as f64 / 1000.0)
    }

    #[test]
    fn delay_mode_reserves_burst_and_rejects_overflow() {
        let now = Arc::new(AtomicU64::new(0));
        let limiter = RateLimiter::new(60, 2, 60, 2, clock(now.clone()));
        let ip = "127.0.0.1".parse().unwrap();
        assert_eq!(limiter.check_search(ip), Decision::Allow);
        assert_eq!(limiter.check_search(ip), Decision::Allow);
        assert_eq!(
            limiter.check_search(ip),
            Decision::Delay(Duration::from_secs(1))
        );
        assert_eq!(
            limiter.check_search(ip),
            Decision::Delay(Duration::from_secs(2))
        );
        assert_eq!(limiter.check_search(ip), Decision::Reject);

        now.store(3000, Ordering::SeqCst);
        assert_eq!(limiter.check_search(ip), Decision::Allow);
    }

    #[test]
    fn nodelay_mode_rejects_without_reserving() {
        let now = Arc::new(AtomicU64::new(0));
        let limiter = RateLimiter::new(60, 2, 60, 1, clock(now));
        let ip = "127.0.0.1".parse().unwrap();
        assert_eq!(limiter.check_suggest(ip), Decision::Allow);
        assert_eq!(limiter.check_suggest(ip), Decision::Reject);
        assert_eq!(limiter.check_suggest(ip), Decision::Reject);
    }
}
