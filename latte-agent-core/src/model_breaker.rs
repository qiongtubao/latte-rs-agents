//! Share explicit retry_on thresholds across short-lived agents. The retry
//! timer for a logical request is separate from availability to other callers.
use crate::config::ModelRetryPolicy;
use crate::credentials::deployment_key;
use latte_ai::{error::AiError, models::Model};
use latte_router::{CircuitBreaker, Clock, SystemClock};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::LazyLock, time::Duration};

#[derive(Default)]
struct Entry {
    policy: ModelRetryPolicy,
    breaker: CircuitBreaker,
}

static ENTRIES: LazyLock<Mutex<HashMap<String, Entry>>> = LazyLock::new(Default::default);

pub(crate) fn configure(model: &Model, policy: &ModelRetryPolicy) {
    let key = deployment_key(model);
    let mut entries = ENTRIES.lock();
    if policy.retry_on.is_empty() {
        entries.remove(&key);
    } else if entries
        .get(&key)
        .is_none_or(|entry| entry.policy != *policy)
    {
        entries.insert(
            key,
            Entry {
                policy: policy.clone(),
                ..Default::default()
            },
        );
    }
}

pub(crate) fn remaining(model: &Model) -> Option<Duration> {
    let entries = ENTRIES.lock();
    let entry = entries.get(&deployment_key(model))?;
    let until = entry.breaker.unavailable_until(&model.id)?;
    (until - SystemClock.now())
        .to_std()
        .ok()
        .filter(|d| !d.is_zero())
}

pub(crate) fn record(model: &Model, error: Option<&AiError>) {
    let entries = ENTRIES.lock();
    let Some(entry) = entries.get(&deployment_key(model)) else {
        return;
    };
    let policy = &entry.policy;
    if let Some(AiError::Api { status, message }) = error {
        if policy.retry_on.contains(status)
            && !matches!(*status, 401 | 402 | 403 | 429)
            && !crate::compaction::is_context_overflow_error(message)
        {
            // Same defaults as latte_router::ModelEntry.
            entry.breaker.record_retry_on(
                &model.id,
                *status,
                policy.retry_on_count.unwrap_or(10).max(1),
                SystemClock.now(),
                Duration::from_secs(u64::from(policy.retry_on_cooldown_secs.unwrap_or(60))),
            );
            return;
        }
    }
    entry.breaker.reset(&model.id);
}
