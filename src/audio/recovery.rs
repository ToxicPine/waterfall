//! Bounded exponential backoff for PulseAudio capture and playback.
use std::time::{Duration, Instant};

/// Bounded exponential backoff settings for automatic audio stream recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackoffPolicy {
    /// Delay before the first reconnect attempt.
    pub initial_delay: Duration,
    /// Upper bound on backoff delay between reconnect attempts.
    pub max_delay: Duration,
    /// Maximum number of consecutive reconnect attempts before giving up.
    pub max_retries: usize,
    /// Minimum duration of healthy streaming before consecutive retry state resets.
    pub stable_reset: Duration,
}

impl BackoffPolicy {
    /// Policy for WebRTC session audio streams (`waterfall-rtc`):
    /// ~4.7 s total across 6 attempts (`100, 200, 400, 800, 1600, 1600` ms) so
    /// PipeWire/PulseAudio restarts and USB/Bluetooth hot-plugs recover while
    /// silence frames keep the RTP session alive.
    pub const RTC: Self = Self {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(1_600),
        max_retries: 6,
        stable_reset: Duration::from_secs(5),
    };

    /// Policy for always-listening wake-word microphone streams:
    /// ~22.2 s total across 9 attempts (`200, 400, 800, 1600, 3200, 4000×4` ms)
    /// to ride out dock replugs, Bluetooth profile transitions, and audio server restarts.
    pub const WAKE: Self = Self {
        initial_delay: Duration::from_millis(200),
        max_delay: Duration::from_secs(4),
        max_retries: 9,
        stable_reset: Duration::from_secs(5),
    };
}

/// Decision returned by [`RetryState::on_failure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    /// Tear down the broken stream, wait `delay`, and attempt reconnection.
    Retry {
        attempt: usize,
        max_retries: usize,
        delay: Duration,
    },
    /// All bounded retries have been exhausted; surface a terminal error.
    Exhausted { attempts: usize },
}

/// Tracks consecutive failure counts, exponential backoff delays, and healthy-stream
/// stability resets so flapping devices exhaust retries while long-lived streams
/// recover quickly on later hot-plug events.
#[derive(Clone, Debug)]
pub struct RetryState {
    policy: BackoffPolicy,
    attempts: usize,
    current_delay: Duration,
    connected_since: Option<Instant>,
    had_activity: bool,
    allow_idle_stability: bool,
}

impl RetryState {
    pub fn new(policy: BackoffPolicy) -> Self {
        Self {
            policy,
            attempts: 0,
            current_delay: policy.initial_delay,
            connected_since: None,
            had_activity: false,
            allow_idle_stability: false,
        }
    }

    /// Allow an idle stream (such as a suspended PulseAudio/PipeWire monitor) to
    /// count as stable once it stays open past `policy.stable_reset` without exiting.
    pub fn with_idle_stability(mut self, allow: bool) -> Self {
        self.allow_idle_stability = allow;
        self
    }

    pub fn policy(&self) -> BackoffPolicy {
        self.policy
    }

    pub fn attempts(&self) -> usize {
        self.attempts
    }

    pub fn mark_connected(&mut self, now: Instant) {
        self.connected_since = Some(now);
        self.had_activity = false;
    }

    pub fn mark_activity(&mut self, now: Instant) {
        self.had_activity = true;
        if self.is_stable_at(now) {
            self.reset_backoff();
        }
    }

    fn is_stable_at(&self, now: Instant) -> bool {
        let active_ok = self.had_activity || self.allow_idle_stability;
        active_ok
            && self.connected_since.is_some_and(|since| {
                now.saturating_duration_since(since) >= self.policy.stable_reset
            })
    }

    fn reset_backoff(&mut self) {
        self.attempts = 0;
        self.current_delay = self.policy.initial_delay;
    }

    pub fn on_failure(&mut self, now: Instant) -> RetryDecision {
        if self.is_stable_at(now) {
            self.reset_backoff();
        }
        self.connected_since = None;
        self.had_activity = false;

        if self.attempts >= self.policy.max_retries {
            return RetryDecision::Exhausted {
                attempts: self.attempts,
            };
        }

        let delay = self.current_delay;
        self.attempts += 1;
        self.current_delay = self
            .current_delay
            .saturating_mul(2)
            .min(self.policy.max_delay);
        RetryDecision::Retry {
            attempt: self.attempts,
            max_retries: self.policy.max_retries,
            delay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_backoff_is_bounded_and_exhausts_cleanly() {
        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(350),
            max_retries: 4,
            stable_reset: Duration::from_secs(5),
        };
        let mut retry = RetryState::new(policy);
        let t0 = Instant::now();

        assert_eq!(
            retry.on_failure(t0),
            RetryDecision::Retry {
                attempt: 1,
                max_retries: 4,
                delay: Duration::from_millis(100),
            }
        );
        assert_eq!(
            retry.on_failure(t0 + Duration::from_millis(100)),
            RetryDecision::Retry {
                attempt: 2,
                max_retries: 4,
                delay: Duration::from_millis(200),
            }
        );
        assert_eq!(
            retry.on_failure(t0 + Duration::from_millis(300)),
            RetryDecision::Retry {
                attempt: 3,
                max_retries: 4,
                delay: Duration::from_millis(350),
            }
        );
        assert_eq!(
            retry.on_failure(t0 + Duration::from_millis(650)),
            RetryDecision::Retry {
                attempt: 4,
                max_retries: 4,
                delay: Duration::from_millis(350),
            }
        );
        assert_eq!(
            retry.on_failure(t0 + Duration::from_secs(1)),
            RetryDecision::Exhausted { attempts: 4 }
        );
    }

    #[test]
    fn flapping_stream_does_not_reset_retries_but_stable_active_stream_does() {
        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(400),
            max_retries: 3,
            stable_reset: Duration::from_secs(5),
        };
        let mut retry = RetryState::new(policy);
        let t0 = Instant::now();

        // Stream opens and immediately fails after 10 ms -> does NOT reset retries.
        retry.mark_connected(t0);
        retry.mark_activity(t0 + Duration::from_millis(5));
        assert_eq!(
            retry.on_failure(t0 + Duration::from_millis(10)),
            RetryDecision::Retry {
                attempt: 1,
                max_retries: 3,
                delay: Duration::from_millis(50),
            }
        );

        // Stream opens, stays open 10 s WITHOUT any activity -> still does NOT reset
        // (guards against stalled audio streams resetting the retry budget).
        retry.mark_connected(t0 + Duration::from_millis(60));
        assert_eq!(
            retry.on_failure(t0 + Duration::from_secs(10)),
            RetryDecision::Retry {
                attempt: 2,
                max_retries: 3,
                delay: Duration::from_millis(100),
            }
        );

        // Stream opens, produces activity, and stays healthy past stable_reset -> resets!
        let t_ok = t0 + Duration::from_secs(11);
        retry.mark_connected(t_ok);
        retry.mark_activity(t_ok + Duration::from_millis(20));
        retry.mark_activity(t_ok + Duration::from_secs(6));
        assert_eq!(retry.attempts(), 0);
        assert_eq!(
            retry.on_failure(t_ok + Duration::from_secs(7)),
            RetryDecision::Retry {
                attempt: 1,
                max_retries: 3,
                delay: Duration::from_millis(50),
            }
        );
    }

    #[test]
    fn idle_stability_allows_suspended_monitor_to_reset_after_stable_uptime() {
        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(200),
            max_retries: 2,
            stable_reset: Duration::from_secs(5),
        };
        let mut retry = RetryState::new(policy).with_idle_stability(true);
        let t0 = Instant::now();
        assert_eq!(
            retry.on_failure(t0),
            RetryDecision::Retry {
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_millis(50),
            }
        );
        retry.mark_connected(t0 + Duration::from_millis(50));
        assert_eq!(
            retry.on_failure(t0 + Duration::from_secs(6)),
            RetryDecision::Retry {
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_millis(50),
            }
        );
    }
}
