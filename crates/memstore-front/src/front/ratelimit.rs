//! Token buckets, one per key (an IP address, a bearer's hash), in a map with a bound on its size.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Most keys a limiter keeps; past it, the ones idle longest are dropped (they were full again anyway).
const MAX_KEYS: usize = 50_000;

/// Who a peer address counts as, for limits: an IPv4 address itself (an IPv4-mapped IPv6 one as that address), an
/// IPv6 address as its /64. One home or host is handed a whole /64, so limits per IPv6 address would give each
/// client 2^64 fresh budgets.
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

#[derive(Debug)]
pub struct Limiter<K> {
    /// Tokens added per second.
    rate: f64,
    /// The bucket's size: how many may come at once.
    burst: f64,
    buckets: Mutex<HashMap<K, Bucket>>,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl<K: Hash + Eq + Clone> Limiter<K> {
    /// `per_minute` on average, with bursts of a sixth of it (at least 5). 0 means no limit.
    pub fn per_minute(per_minute: u32) -> Self {
        let rate = f64::from(per_minute) / 60.0;
        Limiter {
            rate,
            burst: (f64::from(per_minute) / 6.0).max(5.0),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Takes a token for `key`: Ok, or Err with how long until one is there.
    pub fn take(&self, key: &K) -> Result<(), Duration> {
        self.take_at(key, Instant::now())
    }

    /// None where `key` has a token (none is taken), else how long until it has one.
    pub fn wait(&self, key: &K) -> Option<Duration> {
        if self.rate == 0.0 {
            return None;
        }
        let b = self.buckets.lock().unwrap();
        let tokens = self.refilled(b.get(key)?, Instant::now());
        (tokens < 1.0).then(|| Duration::from_secs_f64((1.0 - tokens) / self.rate))
    }

    fn refilled(&self, b: &Bucket, now: Instant) -> f64 {
        (b.tokens + now.duration_since(b.at).as_secs_f64() * self.rate).min(self.burst)
    }

    fn take_at(&self, key: &K, now: Instant) -> Result<(), Duration> {
        if self.rate == 0.0 {
            return Ok(());
        }
        let mut map = self.buckets.lock().unwrap();
        if map.len() >= MAX_KEYS && !map.contains_key(key) {
            let full_after = Duration::from_secs_f64(self.burst / self.rate);
            map.retain(|_, b| now.duration_since(b.at) < full_after);
            if map.len() >= MAX_KEYS {
                // Still full of active keys: start over rather than grow without bound.
                map.clear();
            }
        }
        let b = map.entry(key.clone()).or_insert(Bucket {
            tokens: self.burst,
            at: now,
        });
        let tokens = self.refilled(b, now);
        if tokens >= 1.0 {
            *b = Bucket {
                tokens: tokens - 1.0,
                at: now,
            };
            Ok(())
        } else {
            *b = Bucket { tokens, at: now };
            Err(Duration::from_secs_f64((1.0 - tokens) / self.rate))
        }
    }
}
