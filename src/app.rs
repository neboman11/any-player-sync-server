use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::DefaultBodyLimit,
    http::{HeaderValue, Method, Request, header},
    routing::{delete, get, patch, post},
};
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowOrigin, CorsLayer},
    trace::TraceLayer,
};
use tracing::warn;

use crate::{
    dj_facts, dj_generate, dj_intros, handlers, passages::api as passages_api, plays,
    state::AppContext,
};

pub fn build_router(
    state: Arc<AppContext>,
    cors_allowed_origins: Vec<String>,
    max_body_size: usize,
) -> Router {
    let cors = if cors_allowed_origins.is_empty() {
        warn!(
            "CORS_ALLOWED_ORIGINS is not set — all cross-origin requests will be rejected. \
             Set CORS_ALLOWED_ORIGINS to a comma-separated list of allowed origins."
        );
        CorsLayer::new()
    } else {
        let origins: Vec<HeaderValue> = cors_allowed_origins
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
            ])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
    };

    Router::new()
        .route("/health", get(handlers::health))
        .route("/admin/login", get(handlers::admin_login))
        .route("/admin", get(handlers::admin_index))
        .route(
            "/v1/admin/users",
            get(handlers::admin_list_users).post(handlers::admin_create_user),
        )
        .route(
            "/v1/admin/users/{user_id}/tokens",
            post(handlers::admin_create_token),
        )
        .route(
            "/v1/admin/users/{user_id}/disabled",
            patch(handlers::admin_set_user_disabled),
        )
        .route(
            "/v1/admin/tokens/{token_id}",
            delete(handlers::admin_revoke_token),
        )
        .route(
            "/v1/snapshot",
            get(handlers::get_snapshot).put(handlers::put_snapshot),
        )
        .route("/v1/dj-model/info", get(handlers::dj_model_info))
        .route(
            "/v1/dj-facts",
            get(dj_facts::lookup).post(dj_facts::contribute),
        )
        .route("/v1/dj-facts/{id}/played", post(dj_facts::played))
        .route("/v1/dj-model/download", get(handlers::dj_model_download))
        .route(
            "/v1/dj-voice-model/info",
            get(handlers::dj_voice_model_info),
        )
        .route(
            "/v1/dj-voice-model/download",
            get(handlers::dj_voice_model_download),
        )
        .route("/v1/dj-models", get(handlers::dj_models))
        .route(
            "/v1/dj-models/{model_id}/download",
            get(handlers::dj_model_download_by_id),
        )
        .route("/v1/dj-voice-models", get(handlers::dj_voice_models))
        .route(
            "/v1/dj-voice-models/{voice_id}/download",
            get(handlers::dj_voice_model_download_by_id),
        )
        .route("/v1/dj-passages", get(passages_api::lookup))
        .route("/v1/dj-breaks", post(dj_generate::generate_break))
        .route("/v1/dj-intros/lookup", post(dj_intros::lookup))
        .route(
            "/v1/dj-intros/exclusions",
            get(dj_intros::list_exclusions)
                .put(dj_intros::put_exclusion)
                .delete(dj_intros::delete_exclusion),
        )
        .route(
            "/v1/dj-intros/onsets",
            get(dj_intros::list_onsets)
                .put(dj_intros::put_onset)
                .delete(dj_intros::delete_onset),
        )
        .route("/v1/dj-passages/played", post(passages_api::played))
        .route(
            "/v1/admin/dj-ingest",
            get(passages_api::admin_list_jobs).post(passages_api::admin_ingest),
        )
        .route(
            "/v1/admin/dj-ingest/misses",
            get(passages_api::admin_misses),
        )
        .route(
            "/v1/admin/dj-documents",
            post(passages_api::admin_create_document).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/v1/admin/dj-documents/{id}",
            delete(passages_api::admin_delete_document),
        )
        .route(
            "/v1/state/{namespace}",
            get(handlers::get_namespace).put(handlers::put_namespace),
        )
        .route(
            "/v1/state/app-state",
            get(handlers::get_app_state)
                .put(handlers::put_app_state)
                .patch(handlers::patch_app_state),
        )
        .route("/v1/ws", get(handlers::ws_updates))
        .route("/v1/plays", post(plays::upload).delete(plays::clear))
        .route(
            "/v1/plays/settings",
            get(plays::settings).put(plays::set_settings),
        )
        .route("/v1/plays/review", get(plays::review))
        .layer(DefaultBodyLimit::max(max_body_size))
        .layer(Extension(max_body_size))
        .layer(CompressionLayer::new())
        .layer(cors)
        .layer(
            // Redact query strings on routes handling tokens, DJ metadata or listening history.
            TraceLayer::new_for_http().make_span_with(|request: &Request<_>| {
                let uri = if matches!(
                    request.uri().path(),
                    "/v1/ws"
                        | "/v1/dj-facts"
                        | "/v1/dj-passages"
                        | "/v1/dj-intros/exclusions"
                        | "/v1/dj-intros/onsets"
                        | "/v1/plays"
                        | "/v1/plays/settings"
                        | "/v1/plays/review"
                ) {
                    request.uri().path().to_owned()
                } else {
                    request.uri().to_string()
                };
                tracing::info_span!("request", method = %request.method(), uri = %uri)
            }),
        )
        .with_state(state)
}
