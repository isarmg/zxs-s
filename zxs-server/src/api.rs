mod folders;
mod payload;
mod stream;
mod writes;

use std::{future::Future, sync::Arc};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State as AxState},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde_json::json;

use crate::{
    domain::{
        BUFFER, Blake3Hash, ContainerId, ContainerPage, Error, FileName, Filter, METADATA_LIMIT,
        RecycleFilter, RecycleId, RecyclePage, Result, SessionToken, VersionNum, invalid,
    },
    service::State,
};

type Shared = Arc<State>;

pub fn router(state: Shared) -> Router {
    let protected = Router::new()
        .route("/containers", get(list).post(writes::upload))
        .route(
            "/containers/{id}",
            get(detail).patch(writes::patch).delete(writes::recycle),
        )
        .route("/containers/{id}/prune", post(writes::prune))
        .route("/containers/{id}/versions", post(writes::upload))
        .route(
            "/containers/{id}/versions/{version}/payload",
            get(payload::send),
        )
        .route("/recycle", get(recycle).delete(writes::purge))
        .route("/recycle/{id}", delete(writes::purge))
        .route("/recycle/{id}/restore", post(writes::restore))
        .route(
            "/folders",
            get(folders::list)
                .post(folders::create)
                .patch(folders::relocate)
                .delete(folders::remove),
        )
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authenticate,
        ));
    Router::new()
        .route("/sessions", post(writes::login))
        .route("/sessions/current", delete(writes::logout))
        .merge(protected)
        .layer(DefaultBodyLimit::max(METADATA_LIMIT))
        .with_state(state)
}

async fn authenticate(
    AxState(state): AxState<Shared>,
    request: Request,
    next: Next,
) -> Result<Response> {
    state.authorize(&token(request.headers())?)?;
    Ok(next.run(request).await)
}

fn token(headers: &HeaderMap) -> Result<SessionToken> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.split_once(' '))
        .ok_or(Error::Unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(Error::Unauthorized);
    }
    SessionToken::parse(token).map_err(|_| Error::Unauthorized)
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(job).await?
}

async fn list(
    AxState(state): AxState<Shared>,
    Query(filter): Query<Filter>,
) -> Result<Json<ContainerPage>> {
    blocking(move || state.list(&filter)).await.map(Json)
}

async fn detail(
    AxState(state): AxState<Shared>,
    Path(id): Path<ContainerId>,
) -> Result<Json<crate::domain::Detail>> {
    blocking(move || state.detail(&id)).await.map(Json)
}

async fn recycle(
    AxState(state): AxState<Shared>,
    Query(filter): Query<RecycleFilter>,
) -> Result<Json<RecyclePage>> {
    blocking(move || state.recycle_list(&filter))
        .await
        .map(Json)
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            Self::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Missing(_) => (StatusCode::NOT_FOUND, "not_found"),
            Self::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            Self::FolderMoving(_) => (StatusCode::LOCKED, "folder_moving"),
            Self::Recovery => (StatusCode::SERVICE_UNAVAILABLE, "recovery_required"),
            Self::RecycleFull => (StatusCode::INSUFFICIENT_STORAGE, "recycle_storage_full"),
            Self::RecycleOffline => (StatusCode::INSUFFICIENT_STORAGE, "recycle_storage_offline"),
            Self::Io(error) if error.kind() == std::io::ErrorKind::StorageFull => {
                (StatusCode::INSUFFICIENT_STORAGE, "storage_full")
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        let message = match (&self, status) {
            (_, StatusCode::INTERNAL_SERVER_ERROR) => {
                tracing::error!(error = ?self, "request failed");
                "storage operation failed".into()
            }
            (Self::Io(_), _) => "storage is full".into(),
            _ => self.to_string(),
        };
        let mut response =
            (status, Json(json!({ "code": code, "message": message }))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

pub async fn serve(
    state: Shared,
    listen: std::net::SocketAddr,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(listen = %listener.local_addr()?, "zxs-s listening");
    tokio::select! {
        result = axum::serve(listener, router(state)) => result?,
        () = shutdown => {},
    }
    Ok(())
}
