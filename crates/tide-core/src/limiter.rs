//! Global token-bucket rate limiter.
//!
//! One limiter is shared by every connection of every job, which is what makes
//! the configured speed limit a *total* limit rather than a per-connection one.
//! A zero rate means "unlimited" and costs one atomic load per chunk.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Bucket {
    tokens: f64,
    last: Instant,
}

pub struct RateLimiter {
    rate_bps: AtomicU64,
    bucket: Mutex<Bucket>,
}

impl RateLimiter {
    pub fn new(rate_bps: u64) -> Self {
        Self {
            rate_bps: AtomicU64::new(rate_bps),
            bucket: Mutex::new(Bucket {
                // Start with a full second of credit so the first chunks are not
                // artificially delayed.
                tokens: rate_bps as f64,
                last: Instant::now(),
            }),
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate_bps.load(Ordering::Relaxed)
    }

    pub fn set_rate(&self, rate_bps: u64) {
        self.rate_bps.store(rate_bps, Ordering::Relaxed);
        let mut bucket = self.bucket.lock().unwrap();
        bucket.tokens = bucket.tokens.min(rate_bps as f64);
        bucket.last = Instant::now();
    }

    /// Block (asynchronously) until `n` bytes may be sent.
    pub async fn consume(&self, n: u64) {
        let rate = self.rate_bps.load(Ordering::Relaxed);
        if rate == 0 || n == 0 {
            return;
        }
        loop {
            let wait = {
                let mut bucket = self.bucket.lock().unwrap();
                let now = Instant::now();
                let elapsed = now.duration_since(bucket.last).as_secs_f64();
                bucket.last = now;
                // Allow at most one second of burst so a stalled connection
                // cannot bank credit and then flood.
                bucket.tokens = (bucket.tokens + elapsed * rate as f64).min(rate as f64);
                let need = n as f64;
                if bucket.tokens >= need {
                    bucket.tokens -= need;
                    return;
                }
                (need - bucket.tokens) / rate as f64
            };
            // Sleep in small slices: several workers are waiting on the same
            // bucket and a long sleep would overshoot after a rate change.
            tokio::time::sleep(Duration::from_secs_f64(wait.clamp(0.001, 0.2))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_is_free() {
        let limiter = RateLimiter::new(0);
        let start = Instant::now();
        limiter.consume(10 * 1024 * 1024).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn rate_limits_roughly() {
        let limiter = RateLimiter::new(64 * 1024); // 64 KB/s
        // Drain the initial one-second burst (4 x 16 KiB = 64 KiB, granted
        // instantly by design) so the measured window starts from an empty bucket.
        for _ in 0..4 {
            limiter.consume(16 * 1024).await;
        }
        let start = Instant::now();
        // 4 x 16 KiB = 64 KiB at 64 KB/s -> ~1 s.
        for _ in 0..4 {
            limiter.consume(16 * 1024).await;
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(600),
            "limiter was too permissive: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "limiter was too strict (loaded machine?): {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn rate_can_be_changed_at_runtime() {
        let limiter = RateLimiter::new(1024 * 1024);
        limiter.set_rate(0);
        let start = Instant::now();
        limiter.consume(1024 * 1024).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }
}
