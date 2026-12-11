//! Per-key rate limits for the sign-in routes (plan Decision 8): a token
//! bucket per client address or per email. [`KeyedLimiter`] holds them in
//! an [`ExpiringMap`] so idle keys are dropped and memory stays bounded, in
//! memory and per process. [`SignInLimits`] wraps each in a
//! [`KeyedLimit`], which keeps the buckets in Redis with `[redis]`, so they
//! hold across replicas (issue #357), and uses the in-memory limiter
//! otherwise.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use crate::oauth::expiring::ExpiringMap;
use crate::oauth::ratelimit::TokenBucket;
use crate::shared::limits::KeyedLimit;
use crate::shared::Redis;
use crate::telemetry::metrics::Limiter;

/// Password sign-in attempts per address per [`SIGN_IN_WINDOW`] (spec).
pub const SIGN_IN_PER_IP: u32 = 30;
/// The window of [`SIGN_IN_PER_IP`].
pub const SIGN_IN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Reset requests per email per [`FORGOT_WINDOW`] (spec).
pub const FORGOT_PER_EMAIL: u32 = 3;
/// Reset requests per address per [`FORGOT_WINDOW`] (spec).
pub const FORGOT_PER_IP: u32 = 20;
/// The window of the reset limits.
pub const FORGOT_WINDOW: Duration = Duration::from_secs(60 * 60);
/// The most keys one limiter tracks at once: a bound on its memory (a
/// bucket and its key are well under a kilobyte, so a few tens of MiB for
/// all three limiters at worst).
pub const MAX_LIMITED_KEYS: usize = 100_000;

/// The IPv6 prefix length one limiter key covers. One host is usually
/// handed a whole /64, so per-address keys would let it spray 2^64 of them.
const IPV6_KEY_PREFIX_BITS: u32 = 64;

/// A token bucket per key: `capacity` requests at once, refilled evenly
/// over `per` (so `per` takes an empty bucket back to full).
///
/// In any interval of length `t`, one key gets at most
/// `capacity + t * capacity / per` requests through: the bucket's burst
/// plus what refills meanwhile. A key's bucket is dropped once `per` has
/// passed with no request for it; by then it has refilled to full, so a
/// fresh full bucket in its place grants nothing extra. That keeps the map
/// from growing with keys that are no longer used.
pub struct KeyedLimiter {
    capacity: u32,
    refill_per_sec: f64,
    buckets: ExpiringMap<TokenBucket>,
}

impl KeyedLimiter {
    /// An empty limiter.
    ///
    /// # Arguments
    /// * `capacity` - the burst per key, and the refill per `per`.
    /// * `per` - how long an empty bucket takes to refill, and how long an
    ///   untouched one is kept; more than zero.
    /// * `max_keys` - the most keys tracked at once.
    ///
    /// # Returns
    /// The limiter.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial constructor: builds a value from its arguments"
        )
    )]
    pub fn new(capacity: u32, per: Duration, max_keys: usize) -> Self {
        Self {
            capacity,
            refill_per_sec: f64::from(capacity) / per.as_secs_f64(),
            buckets: ExpiringMap::new(per, max_keys),
        }
    }

    /// Takes one request for `key` if its bucket has one.
    ///
    /// # Arguments
    /// * `key` - an address ([`ip_key`]) or a normalized email.
    /// * `now` - the current instant (passed in, so tests control time).
    ///
    /// # Returns
    /// `true` if the request may go ahead. A full map refuses a new key:
    /// spraying keys must not evict the buckets that are holding someone
    /// back.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn try_take(&self, key: &str, now: Instant) -> bool {
        // One lock covers finding or creating the key's bucket and taking
        // from it, so concurrent first requests share one bucket and no
        // late creator replaces a bucket others have drawn down. Every call
        // renews the bucket for `per` (the map's ttl), the time it takes to
        // refill from empty, so it is only dropped once it is full anyway.
        // `None` (a full map) refuses.
        self.buckets
            .update_or_insert_sliding(
                key,
                now,
                || TokenBucket::new(self.capacity, self.refill_per_sec),
                |bucket| bucket.try_take(now),
            )
            .unwrap_or(false)
    }
}

/// A strict sliding window per key: at most `limit` requests in any
/// interval of length `window`, with no burst-plus-refill (unlike
/// [`KeyedLimiter`]). In memory and per process.
///
/// Each key keeps the instants of its accepted requests that are still inside
/// the window, so a key holds at most `limit` entries; a key with none left is
/// dropped, and a full map prunes the keys whose newest request has left the
/// window before it refuses a new key.
pub struct WindowLimiter {
    limit: usize,
    window: Duration,
    max_keys: usize,
    hits: std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<Instant>>>,
}

impl WindowLimiter {
    /// An empty limiter.
    ///
    /// # Arguments
    /// * `limit` - the most requests per key in any `window`.
    /// * `window` - the interval a request counts for.
    /// * `max_keys` - the most keys tracked at once.
    ///
    /// # Returns
    /// The limiter.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial constructor: builds a value from its arguments"
        )
    )]
    pub fn new(limit: usize, window: Duration, max_keys: usize) -> Self {
        Self {
            limit,
            window,
            max_keys,
            hits: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Counts one request for `key` if the window has room.
    ///
    /// # Arguments
    /// * `key` - what is limited (a user id).
    /// * `now` - the current instant (passed in, so tests control time).
    ///
    /// # Returns
    /// `true` if the request may go ahead. A full map refuses a new key, so
    /// spraying keys cannot evict the entries that hold someone back.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn try_take(&self, key: &str, now: Instant) -> bool {
        // A poisoned lock only means another request panicked mid-update;
        // the queues stay valid, so keep counting.
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = |at: &Instant| now.saturating_duration_since(*at) >= self.window;
        if !hits.contains_key(key) && hits.len() >= self.max_keys {
            hits.retain(|_, queue| queue.back().is_some_and(|newest| !expired(newest)));
            if hits.len() >= self.max_keys {
                return false;
            }
        }
        let queue = hits.entry(key.to_string()).or_default();
        while queue.front().is_some_and(expired) {
            queue.pop_front();
        }
        if queue.len() >= self.limit {
            return false;
        }
        queue.push_back(now);
        true
    }
}

/// The limits the sign-in routes share, held by `App`: in Redis with
/// `[redis]`, so every replica counts against one budget.
pub struct SignInLimits {
    /// Password and passkey sign-in attempts, by address.
    pub sign_in_per_ip: KeyedLimit,
    /// `POST /signin/forgot`, by normalized email.
    pub forgot_per_email: KeyedLimit,
    /// `POST /signin/forgot`, by address.
    pub forgot_per_ip: KeyedLimit,
}

impl SignInLimits {
    /// Empty limiters at the spec's rates.
    ///
    /// # Arguments
    /// * `redis` - the shared Redis, with `[redis]`; `None` keeps the
    ///   buckets in this process's memory.
    ///
    /// # Returns
    /// The limits.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial constructor: builds a value from its arguments"
        )
    )]
    pub fn new(redis: Option<&Redis>) -> Self {
        let keyed = |limiter, capacity, per| {
            KeyedLimit::new(limiter, capacity, per, MAX_LIMITED_KEYS, redis)
        };
        Self {
            sign_in_per_ip: keyed(Limiter::SignInPerIp, SIGN_IN_PER_IP, SIGN_IN_WINDOW),
            forgot_per_email: keyed(Limiter::ForgotPerEmail, FORGOT_PER_EMAIL, FORGOT_WINDOW),
            forgot_per_ip: keyed(Limiter::ForgotPerIp, FORGOT_PER_IP, FORGOT_WINDOW),
        }
    }
}

/// The limiter key of a client address.
///
/// # Arguments
/// * `ip` - from `console_session::client_ip`.
///
/// # Returns
/// An IPv4 address as text; an IPv6 address as its /64 (`2001:db8::/64`),
/// so one host cannot get a bucket per address; or `"unknown"` (requests
/// with no address, such as in-process tests, share one bucket).
#[tracing::instrument(level = "debug", skip_all)]
pub fn ip_key(ip: Option<IpAddr>) -> String {
    // `to_canonical` turns an IPv4-mapped IPv6 address (`::ffff:192.0.2.7`)
    // back into the IPv4 address it carries.
    match ip.map(|ip| ip.to_canonical()) {
        None => "unknown".to_string(),
        Some(IpAddr::V4(v4)) => v4.to_string(),
        Some(IpAddr::V6(v6)) => {
            // `u128::MAX << 64` keeps the top 64 bits (the network part).
            let network = u128::from(v6) & (u128::MAX << (128 - IPV6_KEY_PREFIX_BITS));
            format!(
                "{}/{IPV6_KEY_PREFIX_BITS}",
                std::net::Ipv6Addr::from(network)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(900);

    #[test]
    fn each_key_gets_its_own_capacity() {
        let limiter = KeyedLimiter::new(3, WINDOW, 100);
        let now = Instant::now();
        for _ in 0..3 {
            assert!(limiter.try_take("a", now));
        }
        assert!(!limiter.try_take("a", now));
        assert!(
            limiter.try_take("b", now),
            "another key is not limited by the first"
        );
    }

    #[test]
    fn a_key_refills_over_its_window() {
        let limiter = KeyedLimiter::new(3, WINDOW, 100);
        let now = Instant::now();
        for _ in 0..3 {
            limiter.try_take("a", now);
        }
        // One token comes back every 300 s (3 per 900 s).
        assert!(!limiter.try_take("a", now + Duration::from_secs(200)));
        assert!(limiter.try_take("a", now + Duration::from_secs(301)));
    }

    #[test]
    fn a_full_map_refuses_new_keys_rather_than_forgetting_old_ones() {
        let limiter = KeyedLimiter::new(1, WINDOW, 2);
        let now = Instant::now();
        assert!(limiter.try_take("a", now));
        assert!(limiter.try_take("b", now));
        assert!(!limiter.try_take("c", now));
        // A refused key leaves the old ones held back.
        assert!(!limiter.try_take("a", now));
        // Once the window passes, the expired keys make room.
        assert!(limiter.try_take("c", now + WINDOW + Duration::from_secs(1)));
    }

    /// Runs `try_take(key, now)` on `callers` threads released together by
    /// a barrier, and counts how many were let through.
    fn passed_together(limiter: &KeyedLimiter, key: &str, now: Instant, callers: usize) -> usize {
        let barrier = std::sync::Barrier::new(callers);
        // `thread::scope` lets the threads borrow `limiter` and `barrier`:
        // every thread is joined before the scope returns.
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..callers)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        limiter.try_take(key, now)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("a caller thread"))
                .filter(|passed| *passed)
                .count()
        })
    }

    #[test]
    fn concurrent_first_requests_share_one_bucket() {
        let limiter = KeyedLimiter::new(1, WINDOW, 100);
        let now = Instant::now();

        let passed = passed_together(&limiter, "a", now, 16);

        assert_eq!(passed, 1, "one token, one request through");
        assert!(!limiter.try_take("a", now), "and the next is refused");
    }

    #[test]
    fn an_expired_bucket_is_replaced_exactly_once() {
        let limiter = KeyedLimiter::new(1, WINDOW, 100);
        let start = Instant::now();
        assert!(limiter.try_take("a", start));
        let later = start + WINDOW + Duration::from_secs(1);

        let passed = passed_together(&limiter, "a", later, 16);

        assert_eq!(passed, 1, "the new bucket is shared, not made per caller");
        assert!(!limiter.try_take("a", later));
    }

    #[test]
    fn expiry_never_grants_more_than_the_burst_plus_the_refill() {
        // The review's case: capacity 3 per 900 s. A bucket that expired
        // 900 s after it was made would hand out 3 fresh tokens at t=900.
        let limiter = KeyedLimiter::new(3, WINDOW, 100);
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let takes = |secs: u64, count: usize| {
            (0..count)
                .filter(|_| limiter.try_take("a", at(secs)))
                .count()
        };

        let passed = [takes(0, 1), takes(1, 2), takes(899, 2), takes(900, 3)];

        assert_eq!(passed[..3], [1, 2, 2]);
        // From t=0 to t=900: 3 burst plus 3 refilled, 5 already used.
        assert!(passed[3] <= 1, "{passed:?}");
        // [1, 900] is 899 s: at most 3 + 899 * 3 / 900 < 6 requests.
        assert!(passed[1] + passed[2] + passed[3] <= 5, "{passed:?}");
    }

    #[test]
    fn an_idle_bucket_is_dropped_and_its_replacement_acts_like_a_refilled_one() {
        let limiter = KeyedLimiter::new(3, WINDOW, 100);
        let refilled = TokenBucket::new(3, 3.0 / WINDOW.as_secs_f64());
        let start = Instant::now();
        for _ in 0..3 {
            limiter.try_take("a", start);
            refilled.try_take(start);
        }
        let idle = start + WINDOW;

        // `per` with no request: the map no longer holds the bucket.
        let held = limiter.buckets.update("a", idle, |_| ());
        let fresh: Vec<bool> = (0..4).map(|_| limiter.try_take("a", idle)).collect();
        let kept: Vec<bool> = (0..4).map(|_| refilled.try_take(idle)).collect();

        assert_eq!(held, None, "dropped once idle for `per`");
        assert_eq!(fresh, kept);
        assert_eq!(fresh, [true, true, true, false]);
    }

    #[test]
    fn an_unknown_address_shares_one_key() {
        assert_eq!(ip_key(None), "unknown");
        assert_eq!(
            ip_key(Some("192.0.2.7".parse().expect("an address"))),
            "192.0.2.7"
        );
    }

    #[test]
    fn an_ipv6_host_gets_one_key_for_its_whole_64() {
        let first = ip_key(Some("2001:db8:1:2::1".parse().expect("an address")));
        let second = ip_key(Some(
            "2001:db8:1:2:ffff:ffff:ffff:ffff"
                .parse()
                .expect("an address"),
        ));
        let elsewhere = ip_key(Some("2001:db8:1:3::1".parse().expect("an address")));

        assert_eq!(first, "2001:db8:1:2::/64");
        assert_eq!(first, second);
        assert_ne!(first, elsewhere);
        assert_eq!(
            ip_key(Some("::ffff:192.0.2.7".parse().expect("an address"))),
            "192.0.2.7",
            "an IPv4-mapped address is its IPv4 address"
        );
    }

    #[test]
    fn a_window_allows_the_limit_and_refuses_more_until_it_passes() {
        let limiter = WindowLimiter::new(10, Duration::from_secs(600), 100);
        let start = Instant::now();
        for _ in 0..10 {
            assert!(limiter.try_take("a", start));
        }
        assert!(!limiter.try_take("a", start));
        assert!(!limiter.try_take("a", start + Duration::from_secs(60)));
        assert!(!limiter.try_take("a", start + Duration::from_secs(540)));
        assert!(
            limiter.try_take("b", start + Duration::from_secs(540)),
            "another key has its own window"
        );
        assert!(limiter.try_take("a", start + Duration::from_secs(600)));
    }

    #[test]
    fn a_window_slides_with_the_oldest_request() {
        let limiter = WindowLimiter::new(2, Duration::from_secs(600), 100);
        let start = Instant::now();
        assert!(limiter.try_take("a", start));
        assert!(limiter.try_take("a", start + Duration::from_secs(300)));
        assert!(!limiter.try_take("a", start + Duration::from_secs(599)));
        // The first request has left the window, the second has not.
        assert!(limiter.try_take("a", start + Duration::from_secs(600)));
        assert!(!limiter.try_take("a", start + Duration::from_secs(601)));
    }

    #[test]
    fn a_full_window_map_prunes_idle_keys_and_refuses_new_ones_otherwise() {
        let limiter = WindowLimiter::new(1, Duration::from_secs(600), 2);
        let start = Instant::now();
        assert!(limiter.try_take("a", start));
        assert!(limiter.try_take("b", start + Duration::from_secs(100)));
        assert!(
            !limiter.try_take("c", start + Duration::from_secs(200)),
            "both keys are still counted"
        );
        assert!(
            limiter.try_take("c", start + Duration::from_secs(650)),
            "a's window has passed, so its key is pruned for c"
        );
        assert!(!limiter.try_take("b", start + Duration::from_secs(660)));
    }
}
