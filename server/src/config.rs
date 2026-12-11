//! Runtime configuration, read once from the environment at startup.

use std::{env, net::IpAddr, path::PathBuf, time::Duration};

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: IpAddr,
    pub port: u16,
    pub download_dir: PathBuf,
    pub max_concurrent_downloads: usize,
    pub image_concurrency: usize,
    pub cache_ttl: Duration,
    pub status_ttl: Duration,
    pub request_timeout: Duration,
    pub cors_origins: Vec<String>,
    /// Extra hostname suffixes the image proxy may fetch from.
    pub proxy_extra_hosts: Vec<String>,
    pub browser_enabled: bool,
    /// Use the Chrome-impersonating client for Cloudflare-fronted sources.
    pub impersonation_enabled: bool,
    pub bato_base_url: String,
    pub abuse: AbuseConfig,
}

/// Limits that keep the public API from being used as someone else's free
/// scraper, image CDN or bandwidth source.
#[derive(Debug, Clone)]
pub struct AbuseConfig {
    /// Origins (`https://manga.example.com`) whose pages may call the API.
    /// A request must carry one of them in `Origin` or `Referer`. Empty turns
    /// the check off, which is what local development wants.
    pub allowed_origins: Vec<String>,
    /// Read the client IP from `X-Real-IP` / `X-Forwarded-For`. True behind
    /// Vercel or another proxy that overwrites them; set false when clients
    /// reach the server directly, or they can spoof their way past the limits.
    pub trust_proxy_headers: bool,
    pub rate_limit_enabled: bool,
    /// Serve Swagger UI at `/docs` and the spec at `/openapi.json`.
    pub docs_enabled: bool,
    /// Bearer token for `/tasks`. Unset hides the route entirely.
    pub admin_token: Option<String>,
    pub max_chapters_per_task: usize,
    /// Unfinished downloads one client IP may have at a time.
    pub max_active_tasks_per_ip: usize,
    /// Unfinished downloads across everyone before new ones are refused.
    pub max_queued_tasks: usize,
    /// Times one finished archive may be fetched (retries after a broken
    /// transfer included) before it stops being served.
    pub max_file_fetches: u32,
    /// Largest cover the image proxy will relay.
    pub max_image_bytes: u64,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let _ = dotenvy::dotenv();
        let allowed_origins: Vec<String> = split_list(&var_or("ALLOWED_ORIGINS", ""))
            .into_iter()
            .map(|o| o.trim_end_matches('/').to_ascii_lowercase())
            .collect();
        // CORS follows the origin allowlist unless it is set explicitly.
        let cors_default = if allowed_origins.is_empty() {
            "*".to_string()
        } else {
            allowed_origins.join(",")
        };
        let docs_default = if allowed_origins.is_empty() {
            "true"
        } else {
            "false"
        };
        Ok(Self {
            bind: var_or("BIND", "0.0.0.0").parse()?,
            port: var_or("PORT", "8000").parse()?,
            download_dir: PathBuf::from(var_or("DOWNLOAD_DIR", "./Downloads")),
            max_concurrent_downloads: var_or("MAX_CONCURRENT_DOWNLOADS", "2").parse()?,
            image_concurrency: var_or("IMAGE_CONCURRENCY", "6").parse()?,
            cache_ttl: Duration::from_secs(var_or("CACHE_TTL_SECS", "43200").parse()?),
            status_ttl: Duration::from_secs(var_or("STATUS_TTL_SECS", "60").parse()?),
            request_timeout: Duration::from_secs(var_or("REQUEST_TIMEOUT_SECS", "30").parse()?),
            cors_origins: split_list(&var_or("CORS_ORIGINS", &cors_default)),
            proxy_extra_hosts: split_list(&var_or("PROXY_EXTRA_HOSTS", "")),
            browser_enabled: flag("BROWSER_ENABLED", "false"),
            impersonation_enabled: !var_or("IMPERSONATION_ENABLED", "true")
                .eq_ignore_ascii_case("false"),
            bato_base_url: var_or("BATO_BASE_URL", "https://bato.si")
                .trim_end_matches('/')
                .to_string(),
            abuse: AbuseConfig {
                allowed_origins,
                trust_proxy_headers: flag("TRUST_PROXY_HEADERS", "true"),
                rate_limit_enabled: flag("RATE_LIMIT_ENABLED", "true"),
                docs_enabled: flag("DOCS_ENABLED", docs_default),
                admin_token: env::var("ADMIN_TOKEN")
                    .ok()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty()),
                max_chapters_per_task: var_or("MAX_CHAPTERS_PER_TASK", "100").parse()?,
                max_active_tasks_per_ip: var_or("MAX_ACTIVE_TASKS_PER_IP", "2").parse()?,
                max_queued_tasks: var_or("MAX_QUEUED_TASKS", "20").parse()?,
                max_file_fetches: var_or("MAX_FILE_FETCHES", "5").parse()?,
                max_image_bytes: var_or("MAX_IMAGE_BYTES", "8388608").parse()?,
            },
        })
    }

    /// A config for unit tests: no env, permissive, nothing on the network.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            bind: "127.0.0.1".parse().unwrap(),
            port: 0,
            download_dir: std::env::temp_dir(),
            max_concurrent_downloads: 1,
            image_concurrency: 1,
            cache_ttl: Duration::from_secs(1),
            status_ttl: Duration::from_secs(1),
            request_timeout: Duration::from_secs(1),
            cors_origins: vec![],
            proxy_extra_hosts: vec![],
            browser_enabled: false,
            impersonation_enabled: false,
            bato_base_url: "https://bato.si".into(),
            abuse: AbuseConfig {
                allowed_origins: vec![],
                trust_proxy_headers: true,
                rate_limit_enabled: true,
                docs_enabled: true,
                admin_token: None,
                max_chapters_per_task: 100,
                max_active_tasks_per_ip: 2,
                max_queued_tasks: 20,
                max_file_fetches: 5,
                max_image_bytes: 8 * 1024 * 1024,
            },
        }
    }
}

fn var_or(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn flag(key: &str, default: &str) -> bool {
    var_or(key, default).eq_ignore_ascii_case("true")
}

fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}
