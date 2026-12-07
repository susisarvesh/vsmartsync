//! Lease and retry bounds for the sync worker.
//!
//! The repository does not choose these values. The worker passes
//! `expired_before` from the configured lease when it recovers claims.

use std::time::Duration;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::common::{MAX_POLL_CONCURRENCY, RECOMMENDED_CONCURRENCY};

/// Suggested lease when the operator has not chosen one. Callers pass it
/// explicitly. Recovery does not read this constant.
pub const RECOMMENDED_SYNC_LEASE: Duration = Duration::from_secs(120);

/// Transport failures before a job becomes permanently failed.
pub const DEFAULT_SYNC_MAX_ATTEMPTS: u32 = 5;

/// First wait after a retryable device failure. Later waits double until the cap.
pub const DEFAULT_SYNC_INITIAL_BACKOFF: Duration = Duration::from_secs(15);

pub const DEFAULT_SYNC_MAX_BACKOFF: Duration = Duration::from_secs(600);

/// Pause between passes that find no due work.
pub const DEFAULT_SYNC_IDLE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncWorkerConfig {
    lease: Duration,
    max_attempts: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
    concurrency: usize,
    idle: Duration,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LeaseError {
    #[error("SYNC_LEASE_INVALID")]
    Invalid,
}

impl SyncWorkerConfig {
    pub fn try_new(lease: Duration) -> Result<Self, LeaseError> {
        if lease.is_zero() || chrono::Duration::from_std(lease).is_err() {
            return Err(LeaseError::Invalid);
        }
        Ok(Self {
            lease,
            max_attempts: DEFAULT_SYNC_MAX_ATTEMPTS,
            initial_backoff: DEFAULT_SYNC_INITIAL_BACKOFF,
            max_backoff: DEFAULT_SYNC_MAX_BACKOFF,
            concurrency: RECOMMENDED_CONCURRENCY,
            idle: DEFAULT_SYNC_IDLE,
        })
    }

    pub fn recommended() -> Self {
        Self::try_new(RECOMMENDED_SYNC_LEASE).expect("the recommended lease is a positive duration")
    }

    pub fn with_max_attempts(mut self, attempts: u32) -> Self {
        if attempts > 0 {
            self.max_attempts = attempts.min(100);
        }
        self
    }

    pub fn with_backoff(mut self, initial: Duration, cap: Duration) -> Self {
        if !initial.is_zero() && chrono::Duration::from_std(initial).is_ok() {
            self.initial_backoff = initial;
        }
        if !cap.is_zero() && chrono::Duration::from_std(cap).is_ok() {
            self.max_backoff = cap.max(self.initial_backoff);
        }
        self
    }

    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        if concurrency > 0 {
            self.concurrency = concurrency.min(MAX_POLL_CONCURRENCY);
        }
        self
    }

    pub fn with_idle(mut self, idle: Duration) -> Self {
        if !idle.is_zero() {
            self.idle = idle;
        }
        self
    }

    pub fn lease(self) -> Duration {
        self.lease
    }

    pub fn max_attempts(self) -> u32 {
        self.max_attempts
    }

    pub fn initial_backoff(self) -> Duration {
        self.initial_backoff
    }

    pub fn max_backoff(self) -> Duration {
        self.max_backoff
    }

    pub fn concurrency(self) -> usize {
        self.concurrency
    }

    pub fn idle(self) -> Duration {
        self.idle
    }

    /// Claims at or before this instant no longer belong to the worker that
    /// took them.
    pub fn expired_before(self, now: DateTime<Utc>) -> DateTime<Utc> {
        let lease =
            chrono::Duration::from_std(self.lease).unwrap_or_else(|_| chrono::Duration::zero());
        now - lease
    }
}

#[cfg(test)]
mod tests {
    use super::{SyncWorkerConfig, RECOMMENDED_SYNC_LEASE};
    use chrono::{Duration as ChronoDuration, Utc};

    #[test]
    fn lease_is_chosen_by_the_caller() {
        let now = Utc::now();
        let short = SyncWorkerConfig::try_new(std::time::Duration::from_secs(30)).expect("short");
        let long = SyncWorkerConfig::try_new(std::time::Duration::from_secs(600)).expect("long");
        assert_eq!(short.expired_before(now), now - ChronoDuration::seconds(30));
        assert_eq!(long.expired_before(now), now - ChronoDuration::seconds(600));
        assert_ne!(short.expired_before(now), long.expired_before(now));
    }

    #[test]
    fn zero_lease_is_rejected() {
        assert!(SyncWorkerConfig::try_new(std::time::Duration::ZERO).is_err());
        assert_eq!(
            SyncWorkerConfig::recommended().lease(),
            RECOMMENDED_SYNC_LEASE
        );
    }
}
