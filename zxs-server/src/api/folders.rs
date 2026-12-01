use axum::response::IntoResponse;
use serde::Deserialize;

use crate::domain::{Change, Folder, FolderMove, FolderPage, FolderPath};

use super::{
    AxState, Json, QueryInput, Response, Result, Shared, StatusCode, blocking, blocking_change,
    checked_query,
    writes::{ResultJson, checked},
};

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
    let change = Change::CreateFolder {
        folder: checked(request)?.folder,
    };
    let (folder, created) = blocking(move || state.edit_folder(&change)).await?;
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
    let cross_disk = movement
        .from
        .disk()
        .ok()
        .zip(movement.to.disk().ok())
        .is_some_and(|(from, to)| from != to);
    blocking_change(state, cross_disk, move |state| state.move_folder(movement))
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderQuery {
    folder: FolderPath,
    #[serde(default)]
    recursive: bool,
}

pub async fn remove(
    AxState(state): AxState<Shared>,
    input: QueryInput<FolderQuery>,
) -> Result<Json<Folder>> {
    let input = checked_query(input)?;
    blocking_change(state, input.recursive, move |state| {
        state.remove_folder(input.folder, input.recursive)
    })
    .await
    .map(Json)
}
