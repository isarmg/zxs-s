mod folders;
mod payload;
mod stream;
mod writes;

use std::{future::Future, sync::Arc};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State as AxState, rejection::QueryRejection,
    },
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
type QueryInput<T> = std::result::Result<Query<T>, QueryRejection>;

fn checked_query<T>(input: QueryInput<T>) -> Result<T> {
    input
        .map(|Query(value)| value)
        .map_err(|error| input_error::<serde::de::value::Error>(&error, error.body_text()))
}

fn input_error<E: std::error::Error + 'static>(
    error: &(dyn std::error::Error + 'static),
    fallback: String,
) -> Error {
    // Axum's wrapper displays the input field path, which can itself contain arbitrary text.
    let detail = std::iter::successors(Some(error), |cause| cause.source()).find_map(|cause| {
        cause
            .downcast_ref::<serde_path_to_error::Error<E>>()
            .map(serde_path_to_error::Error::inner)
            .or_else(|| cause.downcast_ref::<E>())
    });
    if let Some(detail) = detail
        && let Some(reason) = detail.to_string().strip_prefix("invalid_name: ")
    {
        return Error::InvalidName(reason.to_owned());
    }
    invalid(fallback)
}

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

async fn blocking_change<T: Send + 'static>(
    state: Shared,
    may_wait_for_writes: bool,
    job: impl FnOnce(&State) -> Result<T> + Send + 'static,
) -> Result<T> {
    // Leave blocking workers available for the writes these operations wait on.
    let slot = if may_wait_for_writes {
        Some(state.freeze_slot().await?)
    } else {
        None
    };
    blocking(move || {
        // Keep the slot until the job exits, even if the HTTP request goes away.
        let _slot = slot;
        job(&state)
    })
    .await
}

async fn list(
    AxState(state): AxState<Shared>,
    filter: QueryInput<Filter>,
) -> Result<Json<ContainerPage>> {
    let filter = checked_query(filter)?;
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
        let reason = match &self {
            Self::PathChanged(_) => Some("path_changed"),
            Self::VersionChanged(_) => Some("version_changed"),
            Self::TargetOccupied(_) => Some("target_occupied"),
            Self::FolderNotEmpty => Some("folder_not_empty"),
            _ => None,
        };
        let (status, code) = match &self {
            _ if reason.is_some() => (StatusCode::CONFLICT, "conflict"),
            Self::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::InvalidName(_) => (StatusCode::BAD_REQUEST, "invalid_name"),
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
        let mut body = json!({"code": code, "message": message});
        if let Some(reason) = reason {
            body["reason"] = reason.into();
        }
        let mut response = (status, Json(body)).into_response();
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

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::mpsc, time::Duration};

    use tokio::sync::oneshot;

    use crate::{service::BLOCKING_THREADS, store::Config, test_support::TestDir};

    use super::{Arc, Error, Result, State, blocking_change, invalid};

    #[test]
    fn a_disconnected_change_holds_its_slot_until_the_worker_finishes() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let config = Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            recycle_dir: store.paths.recycle.clone(),
            password_hash: String::new(),
            data_disks: store.paths.data_disks.clone(),
            recycle_disks: store.paths.recycle_disks.clone(),
        };
        let lock = store.lock()?;
        let state = Arc::new(State::open(store, config, lock, true)?);
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(2)
            .build()?
            .block_on(async {
                // Hold spare admission slots without scheduling any work.
                let mut held = Vec::new();
                for _ in 1..BLOCKING_THREADS / 2 {
                    held.push(state.freeze_slot().await?);
                }

                let (entered, running) = oneshot::channel();
                let (finish, wait) = mpsc::channel();
                let change = tokio::spawn(blocking_change(Arc::clone(&state), true, move |_| {
                    entered.send(()).map_err(|()| Error::Recovery)?;
                    wait.recv().map_err(|_| Error::Recovery)
                }));
                running.await.map_err(|_| Error::Recovery)?;
                change.abort();
                assert!(matches!(change.await, Err(error) if error.is_cancelled()));
                {
                    let mut early_slot = std::pin::pin!(state.freeze_slot());
                    tokio::select! {
                        biased;
                        _ = &mut early_slot => return Err(invalid("the detached change released its slot early")),
                        () = std::future::ready(()) => {}
                    }
                }

                let mut queued = std::pin::pin!(blocking_change(Arc::clone(&state), true, |_| {
                    Ok(())
                }));
                tokio::select! {
                    biased;
                    _ = &mut queued => return Err(invalid("a queued change ran before its turn")),
                    () = std::future::ready(()) => {}
                }
                let ordinary = blocking_change(state, false, |_| Ok(()));
                let result = tokio::time::timeout(Duration::from_secs(3), ordinary).await;
                finish.send(()).map_err(|_| Error::Recovery)?;
                result.map_err(|_| invalid("a queued change blocked ordinary work"))??;
                tokio::time::timeout(Duration::from_secs(3), queued)
                    .await
                    .map_err(|_| invalid("the completed change left its slot unavailable"))?
            })
    }
}
