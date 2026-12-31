//! Key login: the holder of a client key signs in to the console with the
//! key itself and sees that key's own usage — no console account, no other
//! page. `GET /api/v1/auth/key` carries the key as a Bearer credential like
//! an inference call and is public (no session), next to the sign-in
//! endpoints; the panel's recent-requests and usage-trend reads
//! (`GET /api/v1/auth/key/requests`, `GET /api/v1/auth/key/series`) pass the
//! same gate and only ever answer the key's own rows. The key is judged by
//! the inference rules: an unknown, a disabled and an expired key are one
//! indistinguishable rejection, and the key's IP whitelist applies. A valid
//! key used from an address outside its whitelist joins that rejection: no
//! answer says whether a key exists.
//!
//! Rejections are counted per client address. Once an address has collected
//! `key_login_max_failed` of them (default 5) inside `FAILURE_WINDOW`,
//! further attempts from it are refused until those failures have aged out.
//! A valid key still signs in from such an address, but its success leaves
//! the failures where they are: the holder of one key must not be able to
//! keep guessing other keys from the same address.
//!
//! An attempt counts against its address from the moment it is admitted, so
//! a burst of attempts from one address cannot all pass the limit before any
//! of them has failed. An attempt that ends without a rejection gives its
//! place back: a valid key, a request without a key, a gateway that could
//! not read its own state, or a client that hangs up while its key is judged.
use crate::server::AppState;
use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long after it happened a failed attempt stops counting.
const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Addresses whose attempts are held at once. An address beyond it is served
/// but not counted: refusing it would let anyone who can present many
/// addresses switch key login off for everyone.
const MAX_TRACKED_ADDRESSES: usize = 4096;

/// What one client address has against it right now.
#[derive(Default)]
struct Attempts {
    /// Sign-ins from the address that were admitted and not settled yet.
    pending: usize,
    /// When its failures inside the window happened.
    failures: Vec<Instant>,
}

/// Key-login attempts per client address. Process memory only: a restart
/// forgets them.
#[derive(Default)]
pub struct KeyLoginLimiter {
    attempts: Mutex<HashMap<IpAddr, Attempts>>,
}

/// An admitted sign-in attempt. Dropped without `retain_failure`, it gives
/// the attempt's place back: a client that hangs up while its key is judged
/// must not keep the place.
pub struct KeyLoginReservation {
    limiter: std::sync::Arc<KeyLoginLimiter>,
    ip: IpAddr,
    /// When the attempt was admitted: what a failure is dated.
    at: Instant,
    retain: bool,
}

impl KeyLoginReservation {
    /// The key was rejected: the attempt stays counted against the address.
    pub fn retain_failure(&mut self) {
        self.retain = true;
    }
}

impl Drop for KeyLoginReservation {
    fn drop(&mut self) {
        self.limiter.settle(self.ip, self.at, self.retain);
    }
}

impl KeyLoginLimiter {
    /// Admits a sign-in from `ip` and returns its reservation, or `None`
    /// once the address has `limit` attempts inside the window, failed ones
    /// and ones still being judged alike: a burst from one address is
    /// refused as soon as its places are taken, instead of every request
    /// passing the check before any of them has failed. `limit` is at least
    /// 1, as the store reads it.
    pub fn admit(
        self: &std::sync::Arc<Self>,
        ip: IpAddr,
        limit: u64,
        now: Instant,
    ) -> Option<KeyLoginReservation> {
        let mut attempts = self.lock();
        if let Some(state) = attempts.get_mut(&ip) {
            state
                .failures
                .retain(|at| now.duration_since(*at) < FAILURE_WINDOW);
            if usize::try_from(limit)
                .is_ok_and(|limit| state.failures.len() + state.pending >= limit)
            {
                return None;
            }
            state.pending += 1;
        } else if Self::tracks(&mut attempts, ip, now) {
            attempts.insert(
                ip,
                Attempts {
                    pending: 1,
                    failures: Vec::new(),
                },
            );
        }
        Some(KeyLoginReservation {
            limiter: self.clone(),
            ip,
            at: now,
            retain: false,
        })
    }

    /// Settles the attempt from `ip` that was admitted at `at`: a retained
    /// one counts as a failure from then; any other only gives its place
    /// back.
    fn settle(&self, ip: IpAddr, at: Instant, failed: bool) {
        let mut attempts = self.lock();
        if let Some(state) = attempts.get_mut(&ip) {
            state.pending = state.pending.saturating_sub(1);
            if failed {
                state.failures.push(at);
            }
            if state.failures.is_empty() && state.pending == 0 {
                attempts.remove(&ip);
            }
        } else if failed && Self::tracks(&mut attempts, ip, at) {
            // The attempt was admitted while the tracker was full; its
            // failure still counts now that there is room.
            attempts.insert(
                ip,
                Attempts {
                    pending: 0,
                    failures: vec![at],
                },
            );
        }
    }

    /// Whether an attempt from `ip` is counted. An address beyond
    /// `MAX_TRACKED_ADDRESSES` is not, once the failures that have aged out
    /// cannot make room. Without that sweep a burst from many addresses
    /// would keep the tracker full, and the limiter off, for the rest of the
    /// process's life.
    fn tracks(attempts: &mut HashMap<IpAddr, Attempts>, ip: IpAddr, now: Instant) -> bool {
        if attempts.len() >= MAX_TRACKED_ADDRESSES && !attempts.contains_key(&ip) {
            attempts.retain(|_, state| {
                state
                    .failures
                    .retain(|at| now.duration_since(*at) < FAILURE_WINDOW);
                !(state.failures.is_empty() && state.pending == 0)
            });
        }
        attempts.len() < MAX_TRACKED_ADDRESSES || attempts.contains_key(&ip)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Attempts>> {
        self.attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The key of a `Bearer` request header; `None` without one.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Why a sign-in attempt did not produce a panel.
enum Rejection {
    /// The key is not usable: the attempt counts against its address.
    Key(StatusCode, &'static str, &'static str),
    /// The gateway could not read its own state: nothing is counted.
    Unavailable(String),
}

/// How every key the caller may not use answers: unknown, disabled, expired,
/// or valid but not from a whitelisted address. It is inference's answer to
/// an unknown key, so no response says whether a key exists.
const INVALID_KEY: Rejection =
    Rejection::Key(StatusCode::UNAUTHORIZED, "invalid_key", "invalid API key");

impl Rejection {
    fn into_response(self) -> Response {
        match self {
            Self::Key(status, code, message) => crate::admin::coded_error(status, code, message),
            Self::Unavailable(message) => {
                eprintln!("key login unavailable: {message}");
                crate::server::error(StatusCode::INTERNAL_SERVER_ERROR, "key login unavailable")
            }
        }
    }
}

/// The shared gate of every key-panel read. The client address is resolved
/// as an inference call resolves it (the forwarded address behind a trusted
/// proxy): the whitelist judges the same address the key would use for a
/// request. The address's attempts are admitted under the administrator's
/// limit, and the Bearer key is judged by the inference rules. The returned
/// reservation settles the attempt when dropped: a read that ends without a
/// rejection gives its place back.
async fn panel_key(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(KeyLoginReservation, crate::ClientKey), Rejection> {
    let ip = crate::client_ip::client_ip(headers, peer.ip(), state.trusted_proxy);
    let limit = match state.store.key_login_max_failed().await {
        Ok(limit) => limit,
        Err(message) => {
            eprintln!("key login limit unavailable: {message}");
            crate::settings::KEY_LOGIN_MAX_FAILED_DEFAULT
        }
    };
    let limiter = state.key_login_limiter.clone();
    let Some(mut attempt) = limiter.admit(ip, limit, Instant::now()) else {
        return Err(Rejection::Key(
            StatusCode::TOO_MANY_REQUESTS,
            "key_login_blocked",
            "too many key login attempts",
        ));
    };
    // A request without a key did not try to sign in.
    let Some(token) = bearer_token(headers) else {
        return Err(INVALID_KEY);
    };
    // Unknown, disabled and expired keys answer alike, exactly like inference.
    let key = match state.store.authenticate_client(token).await {
        Ok(Some(key)) => key,
        Ok(None) => {
            attempt.retain_failure();
            return Err(INVALID_KEY);
        }
        Err(message) => return Err(Rejection::Unavailable(message)),
    };
    let policy = match state.store.client_policy(key.id).await {
        Ok(policy) => policy,
        Err(message) => return Err(Rejection::Unavailable(message)),
    };
    // A valid key from an address outside its whitelist answers the same way:
    // the response must not say that the key exists.
    if !crate::Store::ip_allowed(&policy, ip) {
        attempt.retain_failure();
        return Err(INVALID_KEY);
    }
    Ok((attempt, key))
}

/// The panel's own limits, all-time usage and quota counters.
async fn load_panel(state: &AppState, key: &crate::ClientKey) -> Result<serde_json::Value, String> {
    let usage = state.store.key_panel_usage(key.id).await?;
    let quota = state.store.key_panel_quota(key.id).await?;
    Ok(json!({
        "key": {
            "id": key.id,
            "name": key.name,
            "expires_at": key.expires_at,
            "models": key.models,
            "token_limit": key.token_limit,
            "max_amount_micros": key.max_amount_micros,
            "rpm": key.rpm,
            "tpm": key.tpm,
        },
        "usage": usage,
        "quota": quota,
    }))
}

/// `GET /api/v1/auth/key`: the key-login panel of the key in the `Bearer`
/// credential.
pub async fn key_panel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let (_attempt, key) = match panel_key(&state, &headers, peer).await {
        Ok(admitted) => admitted,
        Err(rejection) => return rejection.into_response(),
    };
    match load_panel(&state, &key).await {
        Ok(panel) => Json(panel).into_response(),
        Err(message) => Rejection::Unavailable(message).into_response(),
    }
}

/// The recent-requests page the panel reads by default, and the most the
/// endpoint answers at once.
const RECENT_REQUESTS_DEFAULT: i64 = 20;
const RECENT_REQUESTS_MAX: i64 = 50;

/// `GET /api/v1/auth/key/requests?limit=`: the key's own recent requests,
/// newest first — a restricted projection (time, model, status, latency,
/// tokens, cost) that never carries upstream or client details. An
/// out-of-range integer limit is clamped; a limit that is no integer is a
/// bad request, judged before the key so it counts against no address.
pub async fn key_requests(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let limit = match query.get("limit") {
        None => RECENT_REQUESTS_DEFAULT,
        Some(raw) => match raw.parse::<i64>() {
            Ok(limit) => limit.clamp(1, RECENT_REQUESTS_MAX),
            Err(_) => {
                return crate::server::error(StatusCode::BAD_REQUEST, "limit must be an integer");
            }
        },
    };
    let (_attempt, key) = match panel_key(&state, &headers, peer).await {
        Ok(admitted) => admitted,
        Err(rejection) => return rejection.into_response(),
    };
    match state.store.key_recent_requests(key.id, limit).await {
        Ok(requests) => Json(json!({ "requests": requests })).into_response(),
        Err(message) => Rejection::Unavailable(message).into_response(),
    }
}

/// The trend windows the panel offers; every other period is a bad request.
const SERIES_PERIODS: [&str; 3] = ["24 hours", "7 days", "30 days"];

/// `GET /api/v1/auth/key/series?period=`: the key's own usage buckets over
/// one of the panel's windows. The store's key grouping carries the key's
/// name and id beside every bucket; both are stripped — the panel already
/// knows whose data it reads.
pub async fn key_series(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let period = query
        .get("period")
        .map(String::as_str)
        .unwrap_or("24 hours");
    if !SERIES_PERIODS.contains(&period) {
        return crate::server::error(
            StatusCode::BAD_REQUEST,
            "period must be 24 hours, 7 days or 30 days",
        );
    }
    let (_attempt, key) = match panel_key(&state, &headers, peer).await {
        Ok(admitted) => admitted,
        Err(rejection) => return rejection.into_response(),
    };
    let full = match state
        .store
        .usage_series(period, "key", None, None, Some(key.id))
        .await
    {
        Ok(full) => full,
        Err(message) => return Rejection::Unavailable(message).into_response(),
    };
    let series = full["series"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!({
                        "time": row["time"],
                        "requests": row["requests"],
                        "input_tokens": row["input_tokens"],
                        "output_tokens": row["output_tokens"],
                        "cost_micros": row["cost_micros"],
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Json(json!({ "period": period, "window": full["window"], "series": series })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(last: u8) -> IpAddr {
        std::net::Ipv4Addr::new(192, 0, 2, last).into()
    }

    #[test]
    fn an_address_is_refused_once_it_has_the_limit_of_failures_inside_the_window() {
        let limiter = std::sync::Arc::new(KeyLoginLimiter::default());
        let start = Instant::now();
        let ip = address(1);
        for _ in 0..5 {
            limiter.admit(ip, 5, start).unwrap().retain_failure();
        }
        assert!(limiter.admit(ip, 5, start).is_none());
        // Another address is judged on its own attempts.
        assert!(limiter.admit(address(2), 5, start).is_some());
        // The limit is the administrator's: a smaller one refuses sooner.
        assert!(limiter.admit(ip, 3, start).is_none());
        assert!(limiter.admit(ip, 6, start).is_some());
    }

    #[test]
    fn a_burst_from_one_address_is_refused_before_any_of_it_has_failed() {
        let limiter = std::sync::Arc::new(KeyLoginLimiter::default());
        let now = Instant::now();
        let ip = address(2);
        let mut judged = Vec::new();
        for _ in 0..5 {
            judged.push(limiter.admit(ip, 5, now).unwrap());
        }
        // Five attempts are being judged and none has failed yet: the sixth
        // is still refused.
        assert!(limiter.admit(ip, 5, now).is_none());
        // One that ends without a rejection gives its place back.
        drop(judged.pop());
        let mut rejected = limiter.admit(ip, 5, now).unwrap();
        // A rejected key keeps its place as a failure.
        rejected.retain_failure();
        drop(rejected);
        assert!(limiter.admit(ip, 5, now).is_none());
        // The other four end without a rejection: their places open again,
        // beside the one failure.
        drop(judged);
        let mut again = Vec::new();
        for _ in 0..4 {
            again.push(limiter.admit(ip, 5, now).unwrap());
        }
        assert!(limiter.admit(ip, 5, now).is_none());
        drop(again);
    }

    #[test]
    fn failures_age_out_after_the_window() {
        let limiter = std::sync::Arc::new(KeyLoginLimiter::default());
        let start = Instant::now();
        let aged = address(3);
        for _ in 0..4 {
            limiter.admit(aged, 5, start).unwrap().retain_failure();
        }
        // The window is measured from each failure: a new one counts beside
        // those still inside.
        let later = start + Duration::from_secs(9 * 60);
        limiter.admit(aged, 5, later).unwrap().retain_failure();
        assert!(
            limiter
                .admit(aged, 5, start + FAILURE_WINDOW - Duration::from_secs(1))
                .is_none()
        );
        // Once the first four have aged out, only the newer one remains.
        assert!(
            limiter
                .admit(aged, 5, later + Duration::from_secs(61))
                .is_some()
        );
    }

    #[test]
    fn a_request_without_a_bearer_key_carries_no_key() {
        let mut headers = HeaderMap::new();
        assert!(bearer_token(&headers).is_none());
        headers.insert(AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        assert!(bearer_token(&headers).is_none());
        headers.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(bearer_token(&headers).is_none());
        headers.insert(AUTHORIZATION, "Bearer sk-secret ".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("sk-secret"));
    }

    #[test]
    fn a_full_tracker_counts_new_addresses_no_longer_but_never_refuses_them() {
        let limiter = std::sync::Arc::new(KeyLoginLimiter::default());
        let now = Instant::now();
        for last in 0..MAX_TRACKED_ADDRESSES {
            let ip = std::net::Ipv6Addr::new(2001, 0xdb8, 0, 0, 0, 0, 0, last as u16).into();
            limiter.admit(ip, 1, now).unwrap().retain_failure();
        }
        let newcomer = address(9);
        // Served, and its failure not counted.
        limiter.admit(newcomer, 1, now).unwrap().retain_failure();
        assert!(limiter.admit(newcomer, 1, now).is_some());
    }

    #[test]
    fn a_full_tracker_forgets_aged_out_failures_to_count_a_new_address() {
        let limiter = std::sync::Arc::new(KeyLoginLimiter::default());
        let start = Instant::now();
        for last in 0..MAX_TRACKED_ADDRESSES {
            let ip = std::net::Ipv6Addr::new(2001, 0xdb8, 0, 0, 0, 0, 0, last as u16).into();
            limiter.admit(ip, 1, start).unwrap().retain_failure();
        }
        // Every one of those failures has aged out: they must not keep the
        // tracker full for the rest of the process's life.
        let later = start + FAILURE_WINDOW + Duration::from_secs(1);
        let newcomer = address(10);
        limiter.admit(newcomer, 1, later).unwrap().retain_failure();
        assert!(limiter.admit(newcomer, 1, later).is_none());
        assert!(limiter.admit(newcomer, 1, later + FAILURE_WINDOW).is_some());
    }
}
