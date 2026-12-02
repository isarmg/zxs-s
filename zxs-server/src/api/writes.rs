use axum::{body::Body, response::IntoResponse};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use super::{
    Arc, AxState, Blake3Hash, ContainerId, HeaderMap, Json, METADATA_LIMIT, Path, QueryInput,
    RecycleId, Response, Result, ResultJson, Shared, StatusCode, VersionNum, blocking,
    blocking_change, checked, checked_query, header, input_error, invalid, token,
};
use crate::{
    domain::{Commit, Container, Patch, Prune, Recycled, Restore},
    service::{UploadHeaders, UploadIntent},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecycleGuard {
    expected_version: Option<VersionNum>,
}

pub async fn login(
    AxState(state): AxState<Shared>,
    request: ResultJson<Login>,
) -> Result<Response> {
    let password = Zeroizing::new(checked(request)?.password);
    let session = state.login(password).await?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(session),
    )
        .into_response())
}

pub async fn logout(AxState(state): AxState<Shared>, headers: HeaderMap) -> Result<StatusCode> {
    state.logout(&token(&headers)?)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn patch(
    AxState(state): AxState<Shared>,
    Path(id): Path<ContainerId>,
    body: ResultJson<Patch>,
) -> Result<Json<Container>> {
    let patch = checked(body)?;
    blocking(move || state.patch(&id, patch)).await.map(Json)
}

pub async fn prune(
    AxState(state): AxState<Shared>,
    Path(id): Path<ContainerId>,
    body: ResultJson<Prune>,
) -> Result<StatusCode> {
    let request = checked(body)?;
    blocking_change(state, true, move |state| state.prune(&id, request)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn recycle(
    AxState(state): AxState<Shared>,
    Path(id): Path<ContainerId>,
    guard: QueryInput<RecycleGuard>,
) -> Result<Json<Recycled>> {
    let guard = checked_query(guard)?;
    blocking(move || state.recycle(&id, guard.expected_version))
        .await
        .map(Json)
}

pub async fn restore(
    AxState(state): AxState<Shared>,
    Path(id): Path<RecycleId>,
    body: ResultJson<Restore>,
) -> Result<Json<Container>> {
    let restore = checked(body)?;
    blocking(move || state.restore(&id, restore))
        .await
        .map(Json)
}

pub async fn purge(
    AxState(state): AxState<Shared>,
    id: Option<Path<RecycleId>>,
) -> Result<Json<serde_json::Value>> {
    let purged = blocking(move || state.purge(id.as_deref())).await?;
    Ok(Json(serde_json::json!({"purged": purged})))
}

pub async fn upload(
    AxState(state): AxState<Shared>,
    id: Option<Path<ContainerId>>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<Commit>)> {
    let intent = match id {
        Some(Path(id)) => UploadIntent::Append(id, params(&headers)?),
        None => UploadIntent::Create(params(&headers)?),
    };
    let upload_headers = upload_headers(&headers)?;
    let size = upload_headers.size;
    let upload = {
        let state = Arc::clone(&state);
        blocking(move || state.begin_upload(&intent, upload_headers)).await?
    };
    // An empty payload never touches the disk bandwidth the transfer permits ration.
    let permit = match size {
        0 => None,
        _ => Some(state.transfer(None).await?),
    };
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let (input, output) = tokio::join!(
        super::stream::feed(body, sender, size),
        blocking(move || {
            let result = upload.receive(receiver);
            drop(permit);
            result.map(|hash| (upload, hash))
        })
    );
    input?;
    let (upload, hash) = output?;
    let commit = blocking(move || state.finish_upload(*upload, hash)).await?;
    Ok((StatusCode::CREATED, Json(commit)))
}

fn upload_headers(headers: &HeaderMap) -> Result<UploadHeaders> {
    let expected = optional(headers, "zxs-blake3")?
        .map(Blake3Hash::parse)
        .transpose()?;
    let size = required(headers, "content-length")?
        .parse()
        .map_err(|_| invalid("invalid Content-Length"))?;
    if !required(headers, "content-type")?.eq_ignore_ascii_case("application/octet-stream") {
        return Err(invalid("upload requires application/octet-stream"));
    }
    Ok(UploadHeaders { size, expected })
}

/// The single value of a header that may be absent; repeated or non-text values are invalid.
fn optional<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    match (values.next().map(|value| value.to_str()), values.next()) {
        (None, _) => Ok(None),
        (Some(Ok(value)), None) => Ok(Some(value)),
        _ => Err(invalid(format!("missing or invalid {name} header"))),
    }
}

fn required<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    optional(headers, name)?.ok_or_else(|| invalid(format!("missing or invalid {name} header")))
}

fn params<T: DeserializeOwned>(headers: &HeaderMap) -> Result<T> {
    let encoded = required(headers, "zxs-params")?;
    // Reject oversized input before decoding it, then check the exact decoded size.
    if encoded.len() > METADATA_LIMIT.div_ceil(3) * 4 {
        return Err(invalid("Zxs-Params metadata exceeds 1 MiB"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| invalid("invalid Zxs-Params encoding"))?;
    if bytes.len() > METADATA_LIMIT {
        return Err(invalid("Zxs-Params metadata exceeds 1 MiB"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| input_error::<serde_json::Error>(&error, format!("Zxs-Params: {error}")))
}
