mod cursor;
mod model;
mod name_policy;
pub use cursor::{ContainerCursor, RecycleCursor};
mod types;

pub use model::*;
pub use types::*;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{INVALID_NAME_PREFIX}{0}")]
    InvalidName(String),
    #[error("authentication required")]
    Unauthorized,
    #[error("{0}")]
    Missing(&'static str),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    PathChanged(String),
    #[error("{0}")]
    VersionChanged(String),
    #[error("container tags changed")]
    TagsChanged,
    #[error("{0}")]
    TargetOccupied(String),
    #[error("container has an in-flight write")]
    ContainerBusy,
    #[error("the folder is not empty")]
    FolderNotEmpty,
    #[error("storage requires recovery to complete this request")]
    Recovery,
    #[error("registered disk {0} is unavailable")]
    DiskUnavailable(DiskName),
    #[error("internal error: {0}")]
    Internal(&'static str),
    #[error("no readable versions in {0}")]
    DamagedContainer(std::path::PathBuf),
    #[error("payload verification failed: {0}")]
    CorruptPayload(std::path::PathBuf),
    #[error("storage history is incomplete or inconsistent at {0}")]
    IncompleteHistory(std::path::PathBuf),
    #[error("recycle storage is full")]
    RecycleFull,
    #[error("no recycle disk is online")]
    RecycleOffline,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("index: {0}")]
    Index(#[from] rusqlite::Error),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("configuration: {0}")]
    Config(String),
    #[error("background task: {0}")]
    Task(#[from] tokio::task::JoinError),
}

pub type Result<T> = std::result::Result<T, Error>;
pub const BUFFER: usize = 2 * 1024 * 1024;
pub const METADATA_LIMIT: usize = 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 1024;
pub const INVALID_NAME_PREFIX: &str = "invalid_name: ";

pub fn update_hash(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    if bytes.len() < 512 * 1024 {
        hasher.update(bytes);
    } else {
        hasher.update_rayon(bytes);
    }
}

pub fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
