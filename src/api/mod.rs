// whimslink/src/api/mod.rs
mod rest;
mod ws;

use crate::AppState;
use axum::{
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(rest::dashboard))
        .route("/dashboard", get(rest::dashboard))
        .route("/docs", get(rest::docs))
        .route("/docs/", get(rest::docs))
        .route("/version", get(rest::version))
        .route("/v4/info", get(rest::info))
        .route("/v4/stats", get(rest::stats))
        .route("/v4/websocket", get(ws::handler))
        .route("/v4/loadtracks", get(rest::load_tracks).post(rest::load_tracks_post))
        .route("/v4/loadstream", get(rest::load_stream).post(rest::load_stream_post))
        .route("/healthz", get(rest::healthz))
        .route("/metrics", get(rest::metrics))
        .route(
            "/v4/sessions/:session_id/players/:guild_id/sponsorblock",
            get(rest::get_sponsorblock)
                .patch(rest::patch_sponsorblock)
                .post(rest::post_sponsorblock)
                .delete(rest::delete_sponsorblock),
        )
        .route("/v4/loadlyrics", get(rest::load_lyrics))
        .route(
            "/v4/sessions/:session_id/players/:guild_id/lyrics/subscribe",
            post(rest::subscribe_lyrics).delete(rest::unsubscribe_lyrics),
        )
        .route("/v4/decodetrack", get(rest::decode_track))
        .route("/v4/decodetracks", post(rest::decode_tracks))
        .route(
            "/v4/encodetrack",
            get(rest::encode_track).post(rest::encode_track),
        )
        .route("/v4/encodedtracks", post(rest::encode_tracks))
        .route("/v4/encodetracks", post(rest::encode_tracks))
        .route(
            "/v4/sessions/:session_id",
            get(rest::get_session)
                .patch(rest::update_session)
                .put(rest::update_session),
        )
        .route("/v4/sessions/:session_id/players", get(rest::get_players))
        .route(
            "/v4/sessions/:session_id/players/:guild_id",
            get(rest::get_player)
                .patch(rest::update_player)
                .put(rest::update_player)
                .delete(rest::destroy_player),
        )
        // Rate limiting wraps auth so unauthenticated bursts are also limited.
        .layer(middleware::from_fn_with_state(state.clone(), crate::rate_limit::middleware))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

/// Rejects any request whose Authorization header is not the configured password.
async fn auth(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if is_public_dashboard_route(req.method(), req.uri().path()) {
        return Ok(next.run(req).await);
    }
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(given.as_bytes(), state.config.server.password.as_bytes()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

fn is_public_dashboard_route(method: &Method, path: &str) -> bool {
    // HEAD on the panel itself is the open tab's cheap version probe
    // (it reads x-dashboard-rev without downloading the page again).
    (matches!(*method, Method::GET | Method::HEAD)
        && matches!(path, "/" | "/dashboard" | "/docs" | "/docs/"))
        || (*method == Method::GET && matches!(path, "/healthz" | "/metrics"))
}

/// Compares without bailing out at the first wrong byte, so response time does not leak the password.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_static_dashboard_pages_skip_authentication() {
        assert!(is_public_dashboard_route(&Method::GET, "/"));
        assert!(is_public_dashboard_route(&Method::GET, "/dashboard"));
        assert!(is_public_dashboard_route(&Method::GET, "/healthz"));
        assert!(is_public_dashboard_route(&Method::GET, "/docs"));
        assert!(is_public_dashboard_route(&Method::GET, "/docs/"));
        assert!(is_public_dashboard_route(&Method::HEAD, "/"));
        assert!(is_public_dashboard_route(&Method::HEAD, "/dashboard"));
        assert!(is_public_dashboard_route(&Method::HEAD, "/docs"));
        assert!(!is_public_dashboard_route(&Method::POST, "/docs"));
        assert!(!is_public_dashboard_route(&Method::HEAD, "/v4/stats"));
        assert!(!is_public_dashboard_route(&Method::HEAD, "/healthz"));
        assert!(is_public_dashboard_route(&Method::GET, "/metrics"));
        assert!(!is_public_dashboard_route(&Method::GET, "/v4/stats"));
        assert!(!is_public_dashboard_route(&Method::POST, "/dashboard"));
    }
}
