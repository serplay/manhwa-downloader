//! Cover image proxy. Sources block hotlinking or need a `Referer`; the client
//! never talks to them directly.

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use serde::Deserialize;
use url::Url;
use utoipa::IntoParams;

use crate::{
    error::{AppError, AppResult},
    model::FetchTier,
    state::SharedState,
};

/// Hostname suffixes covers are known to live on, beyond each source's own domain.
const KNOWN_IMAGE_HOSTS: &[&str] = &[
    "mangadex.org",
    "mangadex.network",
    "bato.si",
    "bato.to",
    "batcg.org",
    "batocc.org",
    "batotwo.com",
    "mangapill.com",
    "mangahere.cc",
    "fmcdn.mangahere.com",
    "weebcentral.com",
    "compsci88.com",
    "asuracomic.net",
    "asurascans.com",
    "readdetectiveconan.com",
    "mangahere.org",
    "lowee.us",
    "ravenscans.org",
    "tnlycdn.com",
    "kunmanga.com",
    "toonily.com",
    "toongod.org",
    "manhuaus.com",
    "yakshascans.com",
    "wp.com",
];

#[derive(Deserialize, IntoParams)]
pub struct ProxyParams {
    /// Absolute image URL.
    pub url: String,
    /// Referer the host expects.
    pub referer: Option<String>,
}

/// WordPress's Photon CDN (`i0.wp.com` .. `i3.wp.com`) fetches and serves any
/// image on the internet named in its path: `i0.wp.com/<host>/<path>`. Leaving
/// it on the allowlist unconditionally made this route an open image proxy, so
/// a Photon URL is only allowed when the host it wraps is allowed itself.
fn photon_inner_host(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let is_photon = host.strip_suffix(".wp.com").is_some_and(|sub| {
        sub.len() == 2 && sub.starts_with('i') && sub.as_bytes()[1].is_ascii_digit()
    });
    if !is_photon {
        return None;
    }
    let inner = url.path_segments()?.find(|seg| !seg.is_empty())?;
    Some(inner.to_ascii_lowercase())
}

pub fn host_allowed(host: &str, extra: &[String], source_hosts: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    let suffix_match = |allowed: &str| {
        let allowed = allowed.to_ascii_lowercase();
        host == allowed || host.ends_with(&format!(".{allowed}"))
    };
    KNOWN_IMAGE_HOSTS.iter().any(|h| suffix_match(h))
        || extra.iter().any(|h| suffix_match(h))
        || source_hosts.iter().any(|h| suffix_match(h))
}

/// Fetch tier for an image: that of the source whose site the image or its
/// referer belongs to, so Cloudflare-fronted CDNs get the impersonating client.
fn tier_for(state: &SharedState, target: &Url, referer: Option<&str>) -> FetchTier {
    let hosts: Vec<String> = [Some(target.host_str().unwrap_or("")), referer]
        .into_iter()
        .flatten()
        .filter_map(|h| {
            if h.contains("://") {
                Url::parse(h).ok()?.host_str().map(str::to_string)
            } else {
                Some(h.to_string())
            }
        })
        .map(|h| h.to_ascii_lowercase())
        .collect();
    let mut tier = FetchTier::Plain;
    for s in state.registry.all() {
        let Some(site) = Url::parse(&s.meta().base_url).ok().and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_string())
        }) else {
            continue;
        };
        if hosts
            .iter()
            .any(|h| *h == site || h.ends_with(&format!(".{site}")))
        {
            tier = match (tier, s.meta().tier) {
                (FetchTier::Plain, t) => t,
                (t, _) => t,
            };
        }
    }
    tier
}

fn validate_target(state: &SharedState, raw: &str) -> AppResult<Url> {
    let url = Url::parse(raw).map_err(|_| AppError::Validation("invalid image url".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::Validation(
            "image url must be http or https".into(),
        ));
    }
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.to_string(),
        _ => return Err(AppError::Validation("image url must use a hostname".into())),
    };
    let source_hosts: Vec<String> = state
        .registry
        .all()
        .iter()
        .filter_map(|s| Url::parse(&s.meta().base_url).ok())
        .filter_map(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_string())
        })
        .collect();
    let extra = &state.config.proxy_extra_hosts;
    if !host_allowed(&host, extra, &source_hosts) {
        tracing::warn!(%host, "image proxy refused host; add it to PROXY_EXTRA_HOSTS if legitimate");
        return Err(AppError::Validation(format!(
            "image host `{host}` is not allowed"
        )));
    }
    if let Some(inner) = photon_inner_host(&url)
        && (inner.ends_with("wp.com") || !host_allowed(&inner, extra, &source_hosts))
    {
        tracing::warn!(%inner, "image proxy refused a Photon URL wrapping a foreign host");
        return Err(AppError::Validation(format!(
            "image host `{inner}` is not allowed"
        )));
    }
    Ok(url)
}

#[utoipa::path(get, path = "/proxy-image", tag = "images", params(ProxyParams),
    responses(
        (status = 200, description = "The image bytes", content_type = "image/*"),
        (status = 400, body = crate::error::ErrorBody),
        (status = 502, body = crate::error::ErrorBody)))]
pub async fn proxy_image(
    State(state): State<SharedState>,
    Query(params): Query<ProxyParams>,
) -> AppResult<Response> {
    let target = validate_target(&state, &params.url)?;
    let referer = params.referer.filter(|r| !r.is_empty());

    let tier = tier_for(&state, &target, referer.as_deref());
    let mut req = state
        .fetcher
        .get(target.as_str())
        .tier(tier)
        .source("image host")
        .accept_images()
        .attempts(2);
    if let Some(r) = &referer {
        req = req.referer(r);
    }
    let upstream = req.send().await?;
    if !upstream.status.is_success() {
        return Err(AppError::Upstream {
            site: None,
            message: format!("image host responded with HTTP {}", upstream.status),
        });
    }
    let content_type = upstream.content_type().unwrap_or("image/jpeg").to_string();
    if !content_type.starts_with("image/") {
        return Err(AppError::Upstream {
            site: None,
            message: "upstream did not return an image".into(),
        });
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type).unwrap_or(HeaderValue::from_static("image/jpeg")),
    );
    let max_bytes = state.config.abuse.max_image_bytes;
    if let Some(len) = upstream.headers.get(header::CONTENT_LENGTH) {
        if len
            .to_str()
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > max_bytes)
        {
            return Err(AppError::Upstream {
                site: None,
                message: "image is larger than this proxy relays".into(),
            });
        }
        headers.insert(header::CONTENT_LENGTH, len.clone());
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    // Covers never change. Cached on the Vercel CDN, a repeat request is served
    // at the edge and never reaches the container.
    headers.insert(
        header::HeaderName::from_static("cdn-cache-control"),
        HeaderValue::from_static("public, max-age=604800"),
    );
    // Stop relaying once the cap is passed, for hosts that send no length.
    let mut sent: u64 = 0;
    let stream = upstream.into_stream().map(move |chunk| {
        let chunk = chunk?;
        sent += chunk.len() as u64;
        if sent > max_bytes {
            return Err(std::io::Error::other("image exceeded the proxy size cap"));
        }
        Ok(chunk)
    });
    let body = Body::from_stream(stream);
    Ok((StatusCode::OK, headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_matches_suffixes_only() {
        let extra = vec!["cdn.example".to_string()];
        let sources = vec!["mangapill.com".to_string()];
        assert!(host_allowed("uploads.mangadex.org", &extra, &sources));
        assert!(host_allowed("img.cdn.example", &extra, &sources));
        assert!(host_allowed("mangapill.com", &extra, &sources));
        assert!(!host_allowed("evilmangadex.org", &extra, &sources));
        assert!(!host_allowed("localhost", &extra, &sources));
    }

    #[test]
    fn photon_urls_expose_the_wrapped_host() {
        let inner = |u: &str| photon_inner_host(&Url::parse(u).unwrap());
        assert_eq!(
            inner("https://i0.wp.com/toonily.com/wp-content/a.jpg").as_deref(),
            Some("toonily.com")
        );
        assert_eq!(
            inner("https://i3.wp.com/evil.example/x.png").as_deref(),
            Some("evil.example")
        );
        assert_eq!(inner("https://s0.wp.com/x.png"), None);
        assert_eq!(inner("https://toonily.com/x.png"), None);
    }
}
