use axum::response::IntoResponse;
use serde::Deserialize;

use crate::domain::{Folder, FolderMove, FolderPage, FolderPath};

use super::{
    AxState, Json, QueryInput, Response, Result, ResultJson, Shared, StatusCode, blocking, checked,
    checked_query,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderQuery {
    folder: FolderPath,
    #[serde(default)]
    recursive: bool,
}

pub async fn list(
    AxState(state): AxState<Shared>,
    input: QueryInput<FolderQuery>,
) -> Result<Json<FolderPage>> {
    let input = checked_query(input)?;
    blocking(move || state.folders(&input.folder, input.recursive))
        .await
        .map(Json)
}

pub async fn create(
    AxState(state): AxState<Shared>,
    request: ResultJson<Folder>,
) -> Result<Response> {
    let folder = checked(request)?.folder;
    let (folder, created) = blocking(move || state.create_folder(folder)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(folder)).into_response())
}

pub async fn relocate(
    AxState(state): AxState<Shared>,
    request: ResultJson<FolderMove>,
) -> Result<Json<Folder>> {
    let movement = checked(request)?;
    blocking(move || state.move_folder(movement))
        .await
        .map(Json)
}

pub async fn remove(
    AxState(state): AxState<Shared>,
    input: QueryInput<Folder>,
) -> Result<Json<Folder>> {
    let input = checked_query(input)?;
    blocking(move || state.remove_folder(input.folder))
        .await
        .map(Json)
}
