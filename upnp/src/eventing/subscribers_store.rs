use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::AtomicU32},
    time::{Duration, Instant},
};

use url::Url;
use uuid::Uuid;

#[derive(Debug)]
pub struct Subscription {
    expires: Instant,
    urls: Vec<Url>,
    statevar: Option<String>,
    seq_num: AtomicU32,
}

const MAX_ACTIVE_SUBSCRIPTIONS: usize = 100;

impl Subscription {
    pub fn new(urls: Vec<Url>, timeout: Duration, statevar: Option<String>) -> Self {
        Self {
            expires: Instant::now() + timeout,
            urls,
            statevar,
            seq_num: AtomicU32::new(0),
        }
    }

    pub fn seq_num(&self) -> u32 {
        self.seq_num.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires
    }
}

#[derive(Debug)]
pub struct SubscriptionsMemoryStorage {
    storage: Mutex<HashMap<Uuid, Subscription>>,
}

impl SubscriptionsMemoryStorage {
    pub fn new() -> Self {
        Self {
            storage: Mutex::new(HashMap::new()),
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn insert_subscription(&self, sub: Subscription) -> Option<Uuid> {
        let uuid = Uuid::new_v4();
        let mut store = self.storage.lock().unwrap();
        if store.len() >= MAX_ACTIVE_SUBSCRIPTIONS {
            let now = Instant::now();
            store.retain(|k, v| now < v.expires);
            let new_len = store.len();

            tracing::warn!(
                MAX_ACTIVE_SUBSCRIPTIONS,
                new_len,
                "Max subscriptions reached, sweeping expired subscriptions"
            );

            if new_len >= MAX_ACTIVE_SUBSCRIPTIONS {
                tracing::warn!(
                    MAX_ACTIVE_SUBSCRIPTIONS,
                    "Skipping subscription, due to max subscriptions size limit"
                );
                return None;
            }
        }
        store.insert(uuid, sub);
        Some(uuid)
    }

    /// Returns the statevar of the found subscription, or None if subscription is expired or not
    /// found.
    #[tracing::instrument(skip(self))]
    pub fn renew_subscription(&self, uuid: Uuid, timeout: Duration) -> Option<Option<String>> {
        let mut storage = self.storage.lock().unwrap();
        let sub = storage.get_mut(&uuid)?;
        let statevar = sub.statevar.clone();
        let now = Instant::now();
        if sub.is_expired(now) {
            return None;
        }
        sub.expires = now + timeout;
        Some(statevar)
    }

    pub fn incr_atomic_counter(&self, uuid: Uuid) -> Option<u32> {
        let storage = self.storage.lock().unwrap();
        storage.get(&uuid).map(|sub| {
            sub.seq_num
                .fetch_add(1, std::sync::atomic::Ordering::Release)
        })
    }

    #[tracing::instrument(skip(self))]
    pub fn cancel_subscription(&self, uuid: Uuid) -> Option<Uuid> {
        let removed_subscription = self.storage.lock().unwrap().remove(&uuid)?;
        if removed_subscription.is_expired(Instant::now()) {
            return None;
        }
        Some(uuid)
    }
}
