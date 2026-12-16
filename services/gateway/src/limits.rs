//! Body size limits, security headers and rate limits.

use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use http::{HeaderValue, Method, header};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::error::ApiError;

/// The largest request body accepted, the same as the Python server.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

/// Refuses oversized or malformed bodies before any handler runs, and adds
/// the same security headers the Python server sent.
pub async fn body_limit_and_headers(request: Request, next: Next) -> Response {
    if let Some(value) = request.headers().get(header::CONTENT_LENGTH) {
        match value
            .to_str()
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            None => return ApiError::BadRequest("Invalid Content-Length header").into_response(),
            Some(n) if n > MAX_BODY_BYTES as u64 => {
                return ApiError::PayloadTooLarge.into_response();
            }
            Some(_) => {}
        }
    }
    let mut response = next.run(request).await;
    add_security_headers(&mut response);
    response
}

pub fn add_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers
            .entry(name)
            .or_insert(HeaderValue::from_static(value));
    }
}

/// Reads a request body, refusing it once it passes the limit. This catches
/// chunked bodies that carry no `Content-Length`.
pub async fn read_body(body: axum::body::Body) -> Result<bytes::Bytes, ApiError> {
    axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::PayloadTooLarge)
}

pub struct Limiter {
    inner: DefaultKeyedRateLimiter<String>,
    trust_proxy_headers: bool,
}

impl Limiter {
    pub fn new(per_minute: u32, burst: u32, trust_proxy_headers: bool) -> Self {
        let per_minute = NonZeroU32::new(per_minute.max(1)).expect("at least one");
        let burst = NonZeroU32::new(burst.max(1)).expect("at least one");
        Self {
            inner: RateLimiter::keyed(Quota::per_minute(per_minute).allow_burst(burst)),
            trust_proxy_headers,
        }
    }

    /// Who a request counts against: its key when it has one, else its
    /// address. Keys are hashed so they never sit in memory as typed.
    fn bucket(&self, request: &Request) -> String {
        let headers = request.headers();
        let key = headers
            .get("x-api-key")
            .or_else(|| headers.get(header::AUTHORIZATION))
            .map(|v| v.as_bytes());
        if let Some(key) = key {
            let digest = Sha256::digest(key);
            return format!("k:{}", hex::encode(&digest[..12]));
        }
        format!(
            "ip:{}",
            self.client_ip(request)
                .map_or_else(|| "unknown".into(), |ip| ip.to_string())
        )
    }

    fn client_ip(&self, request: &Request) -> Option<IpAddr> {
        if self.trust_proxy_headers
            && let Some(ip) = request
                .headers()
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .and_then(|v| v.trim().parse().ok())
        {
            return Some(ip);
        }
        request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip())
    }

    /// Counts one request against a named bucket.
    pub fn check(&self, bucket: &str) -> Result<(), ApiError> {
        let digest = Sha256::digest(bucket.as_bytes());
        self.inner
            .check_key(&format!("n:{}", hex::encode(&digest[..12])))
            .map_err(|not_until| ApiError::TooManyRequests {
                retry_after_secs: not_until
                    .wait_time_from(DefaultClock::default().now())
                    .as_secs()
                    + 1,
            })
    }

    /// Forgets idle buckets. Called on a timer.
    pub fn sweep(&self) {
        self.inner.retain_recent();
        self.inner.shrink_to_fit();
    }
}

/// Rate limits every route except the health checks.
pub async fn rate_limit(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let exempt = matches!(request.uri().path(), "/" | "/health" | "/ready")
        || request.method() == Method::OPTIONS;
    if !exempt {
        let bucket = state.limiter.bucket(&request);
        if let Err(not_until) = state.limiter.inner.check_key(&bucket) {
            let wait = not_until.wait_time_from(DefaultClock::default().now());
            return ApiError::TooManyRequests {
                retry_after_secs: wait.as_secs() + 1,
            }
            .into_response();
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_key_shares_a_bucket() {
        let limiter = Limiter::new(60, 2, false);
        let req = || {
            Request::builder()
                .header("x-api-key", "abc")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let a = limiter.bucket(&req());
        assert_eq!(a, limiter.bucket(&req()));
        assert!(!a.contains("abc"));
        assert!(limiter.inner.check_key(&a).is_ok());
        assert!(limiter.inner.check_key(&a).is_ok());
        assert!(limiter.inner.check_key(&a).is_err());
    }

    #[test]
    fn forwarded_for_only_when_trusted() {
        let req = Request::builder()
            .header("x-forwarded-for", "203.0.113.9, 10.0.0.1")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(Limiter::new(1, 1, false).bucket(&req), "ip:unknown");
        assert_eq!(Limiter::new(1, 1, true).bucket(&req), "ip:203.0.113.9");
    }
}
