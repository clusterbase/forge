use axum::{
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};

use super::{AppState, WebApp};

pub(crate) async fn health() -> &'static str {
    "ok"
}

pub(crate) async fn ready() -> &'static str {
    "ready"
}

pub(crate) async fn metrics<S>(State(state): State<AppState<S>>) -> Response
where
    S: Send + Sync + 'static,
{
    state.telemetry.render_metrics().map_or_else(
        |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |rendered| {
            (
                [(
                    header::CONTENT_TYPE,
                    "application/openmetrics-text; version=1.0.0; charset=utf-8",
                )],
                rendered,
            )
                .into_response()
        },
    )
}

pub(crate) async fn web_config<S>(State(state): State<AppState<S>>) -> Response
where
    S: Send + Sync + 'static,
{
    state.web_app.as_ref().map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        WebApp::config_response,
    )
}

pub(crate) async fn web_fallback<S>(State(state): State<AppState<S>>, uri: Uri) -> Response
where
    S: Send + Sync + 'static,
{
    match &state.web_app {
        Some(web_app) => web_app.response(&uri).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
