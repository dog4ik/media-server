use axum::extract::State;

use crate::{APP_RESOURCES, api::Json, app_state::AppState, resources};
use utoipa_axum::{router::OpenApiRouter, routes};

/// Server resources
#[utoipa::path(
    get,
    path = "/resources",
    responses(
        (status = 200, body = resources::Resources),
    ),
    tag = "Resources",
)]
async fn resources(
    State(AppState { db, .. }): State<AppState>,
) -> crate::Result<Json<resources::Resources>> {
    Ok(Json(resources::fetch(db.clone()).await?))
}

/// Clear tmp data
#[utoipa::path(
    delete,
    path = "/resources/tmp",
    responses(
        (status = 200),
    ),
    tag = "Resources",
)]
async fn clear_tmp() -> crate::Result<()> {
    crate::utils::clear_directory(&APP_RESOURCES.temp_path).await?;
    Ok(())
}

pub(super) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(resources))
        .routes(routes!(clear_tmp))
}
