use axum::{body::Body, http::Method};

use super::{
    Arc, AxState, ContainerId, Error, FileName, Path, Response, Result, Shared, VersionNum,
    blocking, header,
};

pub async fn send(
    AxState(state): AxState<Shared>,
    Path((id, number)): Path<(ContainerId, VersionNum)>,
    method: Method,
) -> Result<Response> {
    let open = || {
        let lookup = Arc::clone(&state);
        let id = id.clone();
        blocking(move || lookup.open_payload(&id, number))
    };
    let (mut version, mut file) = open().await?;
    let body = if method == Method::GET && version.size > 0 {
        let slots = state.transfer_slots(Some(version.size));
        let permit = if let Ok(permit) = Arc::clone(&slots).try_acquire_owned() {
            permit
        } else {
            // A queued request must not keep a pruned or recycled payload alive.
            drop(file);
            let permit = slots.acquire_owned().await.map_err(|_| Error::Recovery)?;
            (version, file) = open().await?;
            permit
        };
        super::stream::download(file, version.size, permit)
    } else {
        Body::empty()
    };
    Response::builder()
        .header(header::ETAG, format!("\"{}\"", version.blake3))
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, version.size)
        .header(
            header::CONTENT_DISPOSITION,
            disposition(&version.name_at_commit),
        )
        .body(body)
        .map_err(|_| Error::Internal("invalid payload response headers"))
}

fn disposition(name: &FileName) -> String {
    use std::fmt::Write;
    let mut output = "inline; filename*=UTF-8''".to_owned();
    for byte in name.as_str().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            output.push(char::from(byte));
        } else {
            let _ = write!(output, "%{byte:02X}");
        }
    }
    output
}
