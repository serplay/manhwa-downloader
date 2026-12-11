//! HTTP surface. Every route is documented in OpenAPI at `/docs`.

pub mod chapters;
pub mod download;
pub mod guard;
pub mod health;
pub mod proxy;
pub mod search;
pub mod sources;
pub mod status;

use std::time::Duration;

use axum::{
    Router,
    extract::Request,
    http::{HeaderName, HeaderValue, Method, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowOrigin, Any, CorsLayer},
    limit::RequestBodyLimitLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_swagger_ui::SwaggerUi;

use crate::state::SharedState;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Manhwa Downloader API",
        description = "Search manga sources, list chapters, and build downloadable archives.",
        version = env!("CARGO_PKG_VERSION")
    ),
    tags(
        (name = "sources", description = "Source catalogue and health"),
        (name = "catalogue", description = "Search and chapter listings"),
        (name = "downloads", description = "Background download tasks"),
        (name = "images", description = "Cover image proxy"),
        (name = "system", description = "Health and diagnostics")
    )
)]
struct ApiDoc;

/// The documented routes and the OpenAPI document that describes them.
fn documented() -> (Router<SharedState>, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health::health))
        .routes(routes!(sources::list_sources))
        .routes(routes!(search::search))
        .routes(routes!(chapters::chapters))
        .routes(routes!(proxy::proxy_image))
        .routes(routes!(download::start_download))
        .routes(routes!(download::status))
        .routes(routes!(download::events))
        .routes(routes!(download::file))
        .routes(routes!(download::cancel))
        .routes(routes!(download::list_tasks))
        .split_for_parts()
}

/// The OpenAPI document as pretty JSON, for `manhwa-server --openapi`. The
/// client generates its TypeScript types from this without running the server.
pub fn openapi_json() -> String {
    documented()
        .1
        .to_pretty_json()
        .expect("OpenAPI document serializes")
}

/// Crawlers have no business on the API domain; the frontend's own robots.txt
/// keeps them off its pages.
async fn robots() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "User-agent: *\nDisallow: /\n",
    )
}

/// `CDN-Cache-Control` lets the Vercel CDN answer repeat catalogue requests
/// itself, so they never reach the container (and never cost origin transfer).
/// Browsers ignore it; their caching is left to `Cache-Control`.
async fn cdn_cache(req: Request, next: Next) -> Response {
    let ttl = if req.method() != Method::GET {
        None
    } else {
        match req.uri().path() {
            "/search" => Some("public, max-age=120"),
            "/chapters" => Some("public, max-age=600"),
            "/sources" => Some("public, max-age=60"),
            _ => None,
        }
    };
    let mut res = next.run(req).await;
    if let Some(ttl) = ttl
        && res.status().is_success()
    {
        res.headers_mut().insert(
            HeaderName::from_static("cdn-cache-control"),
            HeaderValue::from_static(ttl),
        );
    }
    res
}

pub fn router(state: SharedState) -> Router {
    let (modern, api) = documented();

    let cors = if state.config.cors_origins.iter().any(|o| o == "*") {
        CorsLayer::new().allow_origin(Any)
    } else {
        let origins: Vec<HeaderValue> = state
            .config
            .cors_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        CorsLayer::new().allow_origin(AllowOrigin::list(origins))
    }
    .allow_methods(Any)
    .allow_headers(Any)
    // The client reads these when it probes a finished archive cross-origin.
    .expose_headers([
        header::CONTENT_DISPOSITION,
        header::CONTENT_LENGTH,
        header::RETRY_AFTER,
    ]);

    let mut app = Router::new()
        .merge(modern)
        .route("/robots.txt", get(robots));
    if state.config.abuse.docs_enabled {
        app = app.merge(SwaggerUi::new("/docs").url("/openapi.json", api));
    }

    app.layer(middleware::from_fn(cdn_cache))
        .layer(middleware::from_fn_with_state(state.clone(), guard::guard))
        // A download request is a list of chapter ids; nothing legitimate is bigger.
        .layer(RequestBodyLimitLayer::new(256 * 1024))
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            Duration::from_secs(120),
        ))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state)
}
