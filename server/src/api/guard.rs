//! Abuse protection in front of every route: an origin check, so the API only
//! serves pages of the site it belongs to, and per-client-IP rate limits, so
//! one client cannot turn it into a free scraper, image CDN or bandwidth pipe.
//!
//! Both are in-process. Behind Vercel the container can run as more than one
//! instance, so each instance keeps its own counts; the Vercel Firewall rules
//! documented in the README are the edge-wide backstop.

use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use dashmap::DashMap;

use crate::{error::AppError, state::SharedState};

/// The client address a request is accounted to, inserted as a request
/// extension for handlers that need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientIp(pub IpAddr);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    /// Search, chapters, sources.
    Catalogue,
    /// Task status polls and event streams.
    Task,
    /// Cover image proxy.
    Image,
    /// Starting a download.
    DownloadStart,
    /// Fetching a finished archive.
    File,
}

impl Bucket {
    /// (burst capacity, tokens refilled per second)
    fn limits(self) -> (f64, f64) {
        match self {
            Self::Catalogue => (40.0, 0.5),            // ~30/min sustained
            Self::Task => (120.0, 2.0),                // fallback polling of a few tasks
            Self::Image => (150.0, 2.0),               // a page of covers, then ~120/min
            Self::DownloadStart => (5.0, 1.0 / 360.0), // 5 at once, then 10/hour
            Self::File => (10.0, 1.0 / 120.0),         // 10 at once, then 30/hour
        }
    }

    pub fn for_request(method: &Method, path: &str) -> Self {
        if path.starts_with("/proxy-image") {
            Self::Image
        } else if path.starts_with("/download/file") {
            Self::File
        } else if path == "/download" && method == Method::POST {
            Self::DownloadStart
        } else if path.starts_with("/download/") {
            Self::Task
        } else {
            Self::Catalogue
        }
    }
}

struct TokenBucket {
    tokens: f64,
    last: Instant,
}

/// Token buckets keyed by client and bucket.
#[derive(Default)]
pub struct RateLimiter {
    buckets: DashMap<(ClientIp, Bucket), TokenBucket>,
}

impl RateLimiter {
    /// Take one token. On refusal, how long until one is available.
    pub fn check(&self, ip: ClientIp, bucket: Bucket) -> Result<(), Duration> {
        self.check_at(ip, bucket, Instant::now())
    }

    fn check_at(&self, ip: ClientIp, bucket: Bucket, now: Instant) -> Result<(), Duration> {
        let (capacity, rate) = bucket.limits();
        let mut entry = self.buckets.entry((ip, bucket)).or_insert(TokenBucket {
            tokens: capacity,
            last: now,
        });
        let elapsed = now.saturating_duration_since(entry.last).as_secs_f64();
        entry.tokens = (entry.tokens + elapsed * rate).min(capacity);
        entry.last = now;
        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - entry.tokens) / rate).max(Duration::from_secs(1)))
        }
    }

    /// Forget clients that have been idle long enough to be back at full burst.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.buckets.retain(|(_, bucket), b| {
            let (capacity, rate) = bucket.limits();
            let full_after = Duration::from_secs_f64(capacity / rate);
            now.saturating_duration_since(b.last) < full_after
        });
    }

    pub async fn sweep_forever(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tick.tick().await;
            self.sweep();
        }
    }
}

/// The client's address. Behind a proxy that overwrites the forwarding headers
/// (Vercel does) those are authoritative; otherwise only the socket peer is.
/// IPv6 clients are grouped by /64, since one host usually controls a whole one.
pub fn client_ip(headers: &HeaderMap, peer: Option<IpAddr>, trust_proxy: bool) -> ClientIp {
    let from_headers = || {
        let real = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok());
        real.or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .and_then(|v| v.trim().parse::<IpAddr>().ok())
        })
    };
    let ip = if trust_proxy { from_headers() } else { None }
        .or(peer)
        .unwrap_or(IpAddr::from([0, 0, 0, 0]));
    ClientIp(match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    })
}

/// Whether the request comes from a page of an allowed origin. Browsers send
/// `Origin` on fetch, XHR and EventSource, and `Referer` on `<img>` and plain
/// navigations. Neither stops a determined scraper that forges headers (the
/// rate limits are for that), but it ends hotlinking and casual reuse.
pub fn origin_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let matches = |origin: &str| {
        let origin = origin.trim().trim_end_matches('/').to_ascii_lowercase();
        allowed.contains(&origin)
    };
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return matches(origin);
    }
    headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| url::Url::parse(r).ok())
        .map(|u| matches(&u.origin().ascii_serialization()))
        .unwrap_or(false)
}

/// Paths open to anyone: liveness checks and crawler instructions.
fn is_public(path: &str) -> bool {
    matches!(path, "/health" | "/robots.txt")
}

pub async fn guard(State(state): State<SharedState>, mut req: Request, next: Next) -> Response {
    let abuse = &state.config.abuse;
    let path = req.uri().path().to_string();
    // Present when served with connect info (always, from main); absent in tests.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let ip = client_ip(req.headers(), peer, abuse.trust_proxy_headers);
    req.extensions_mut().insert(ip);

    // CORS preflights carry no credentials and are answered by the CORS layer.
    if req.method() == Method::OPTIONS || is_public(&path) {
        return next.run(req).await;
    }
    if !origin_allowed(req.headers(), &abuse.allowed_origins) {
        tracing::info!(ip = %ip.0, %path, "refused request from a foreign origin");
        return AppError::Forbidden("this API only serves its own site".into()).into_response();
    }
    if abuse.rate_limit_enabled {
        let bucket = Bucket::for_request(req.method(), &path);
        if let Err(retry_after) = state.limiter.check(ip, bucket) {
            tracing::info!(ip = %ip.0, %path, ?bucket, "rate limited");
            return AppError::RateLimited {
                retry_after_secs: retry_after.as_secs().max(1),
            }
            .into_response();
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn origin_check_accepts_origin_or_referer_of_the_site() {
        let allowed = vec!["https://manga.example.com".to_string()];
        assert!(origin_allowed(
            &headers(&[("origin", "https://manga.example.com")]),
            &allowed
        ));
        assert!(origin_allowed(
            &headers(&[("referer", "https://manga.example.com/?q=solo")]),
            &allowed
        ));
        assert!(!origin_allowed(&headers(&[]), &allowed));
        assert!(!origin_allowed(
            &headers(&[("origin", "https://evil.example")]),
            &allowed
        ));
        assert!(!origin_allowed(
            &headers(&[("referer", "https://manga.example.com.evil.example/")]),
            &allowed
        ));
        // A forged Referer does not rescue a foreign Origin.
        assert!(!origin_allowed(
            &headers(&[
                ("origin", "https://evil.example"),
                ("referer", "https://manga.example.com/")
            ]),
            &allowed
        ));
        assert!(origin_allowed(&headers(&[]), &[]));
    }

    #[test]
    fn client_ip_prefers_proxy_headers_only_when_trusted() {
        let h = headers(&[("x-forwarded-for", "203.0.113.7, 10.0.0.1")]);
        let peer = Some("10.0.0.1".parse().unwrap());
        assert_eq!(
            client_ip(&h, peer, true).0,
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&h, peer, false).0,
            "10.0.0.1".parse::<IpAddr>().unwrap()
        );
        let h = headers(&[("x-real-ip", "2001:db8:1:2:3:4:5:6")]);
        assert_eq!(
            client_ip(&h, None, true).0,
            "2001:db8:1:2::".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn buckets_refuse_after_burst_and_refill() {
        let limiter = RateLimiter::default();
        let ip = ClientIp("198.51.100.1".parse().unwrap());
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(limiter.check_at(ip, Bucket::DownloadStart, t0).is_ok());
        }
        let wait = limiter.check_at(ip, Bucket::DownloadStart, t0).unwrap_err();
        assert!(wait >= Duration::from_secs(300));
        assert!(
            limiter
                .check_at(ip, Bucket::DownloadStart, t0 + Duration::from_secs(361))
                .is_ok()
        );
        // Another client is unaffected.
        let other = ClientIp("198.51.100.2".parse().unwrap());
        assert!(limiter.check_at(other, Bucket::DownloadStart, t0).is_ok());
    }

    #[test]
    fn requests_map_to_buckets() {
        assert_eq!(
            Bucket::for_request(&Method::GET, "/proxy-image"),
            Bucket::Image
        );
        assert_eq!(
            Bucket::for_request(&Method::POST, "/download"),
            Bucket::DownloadStart
        );
        assert_eq!(
            Bucket::for_request(&Method::GET, "/download/file/x"),
            Bucket::File
        );
        assert_eq!(
            Bucket::for_request(&Method::GET, "/download/status/x"),
            Bucket::Task
        );
        assert_eq!(
            Bucket::for_request(&Method::GET, "/search"),
            Bucket::Catalogue
        );
    }
}
