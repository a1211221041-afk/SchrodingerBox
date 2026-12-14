use std::sync::Mutex;
use std::time::{Duration, Instant};

struct BucketState {
    available_bytes: f64,
    last_refill: Instant,
}

/// Lightweight, allocation-free async token bucket rate limiter in bytes/sec.
///
/// When `rate_bytes_per_sec == 0`, rate limiting is disabled and [`acquire`] returns immediately.
pub struct TokenBucket {
    rate_bytes_per_sec: u64,
    burst_bytes: f64,
    state: Mutex<BucketState>,
}

impl TokenBucket {
    /// Creates a new token bucket. `burst_bytes` is clamped to at least 1 byte when rate > 0.
    pub fn new(rate_bytes_per_sec: u64, burst_bytes: u64) -> Self {
        let effective_burst = if rate_bytes_per_sec == 0 {
            0.0
        } else {
            burst_bytes.max(1) as f64
        };
        Self {
            rate_bytes_per_sec,
            burst_bytes: effective_burst,
            state: Mutex::new(BucketState {
                available_bytes: effective_burst,
                last_refill: Instant::now(),
            }),
        }
    }

    /// Reserves `bytes` tokens, asynchronously sleeping only for the exact deficit duration.
    pub async fn acquire(&self, bytes: usize) {
        if self.rate_bytes_per_sec == 0 || bytes == 0 {
            return;
        }
        let wait = self.reserve(bytes, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    fn reserve(&self, bytes: usize, now: Instant) -> Duration {
        let rate = self.rate_bytes_per_sec as f64;
        let requested = bytes as f64;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = now.saturating_duration_since(guard.last_refill).as_secs_f64();
        if elapsed > 0.0 {
            guard.available_bytes = (guard.available_bytes + elapsed * rate).min(self.burst_bytes);
            guard.last_refill = now;
        }

        guard.available_bytes -= requested;
        if guard.available_bytes >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((-guard.available_bytes) / rate)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn token_bucket_paces_traffic_to_configured_rate() {
        // 200 KiB/s rate with 32 KiB initial burst.
        let bucket = TokenBucket::new(200_000, 32_000);
        let start = Instant::now();
        // First 32 KiB consumes burst immediately; next 60 KiB requires ~300 ms.
        bucket.acquire(32_000).await;
        bucket.acquire(60_000).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(240),
            "expected >= 240ms throttle delay, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn unlimited_token_bucket_returns_immediately() {
        let bucket = TokenBucket::new(0, 0);
        let start = Instant::now();
        bucket.acquire(10_000_000).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }
}
