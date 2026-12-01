mod local;
mod model;
mod types;
pub(crate) use types::validate_tags;

pub use local::*;
pub use model::*;
pub use types::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    #[error("文件位置已改变，请刷新并确认新位置")]
    PathChanged,
    #[error("版本已改变，请刷新版本信息后重新确认")]
    VersionChanged,
    #[error("目标路径已被占用，请选择其他位置或名称")]
    TargetOccupied,
    #[error("目录中仍有内容。如需回收整个目录，请明确选择递归删除")]
    FolderNotEmpty,
}

impl ConflictReason {
    pub(crate) fn from_wire(value: &str) -> Option<Self> {
        match value {
            "path_changed" => Some(Self::PathChanged),
            "version_changed" => Some(Self::VersionChanged),
            "target_occupied" => Some(Self::TargetOccupied),
            "folder_not_empty" => Some(Self::FolderNotEmpty),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("symbolic links are not part of a workspace: {0}")]
    SymbolicLink(std::path::PathBuf),
    #[error("HTTP {status}: {message}")]
    Remote { status: u16, message: String },
    #[error("HTTP 409: {message}。{reason}")]
    RemoteConflict {
        reason: ConflictReason,
        message: String,
    },
    #[error("HTTP 401: {0}")]
    PasswordRejected(String),
    #[error("{0}")]
    LocalConflict(String),
    #[error("HTTP 409: {0}")]
    CommitConflict(String, CommitTarget),
    #[error("本地内容需要先提交或备份后才能检出")]
    CheckoutConflict,
    #[error("上次检出中断，请核对或备份改动后重新检出")]
    CheckoutInterrupted,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("workspace index: {0}")]
    Index(#[from] rusqlite::Error),
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("HTTP: {0}")]
    Http(#[from] Box<ureq::Error>),
    #[error("ZIP: {0}")]
    Zip(#[from] zip::result::ZipError),
}

impl Error {
    #[must_use]
    pub fn conflict_reason(&self) -> Option<ConflictReason> {
        match self {
            Self::RemoteConflict { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) | Self::SymbolicLink(_) => 400,
            Self::Remote { status, .. } => *status,
            Self::PasswordRejected(_) => 401,
            Self::RemoteConflict { .. }
            | Self::LocalConflict(_)
            | Self::CommitConflict(..)
            | Self::CheckoutConflict
            | Self::CheckoutInterrupted => 409,
            Self::Http(_) => 502,
            _ => 500,
        }
    }
}

impl From<ureq::Error> for Error {
    fn from(error: ureq::Error) -> Self {
        Self::Http(Box::new(error))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
pub const BUFFER: usize = 4 * 1024 * 1024;
pub const METADATA_LIMIT: usize = 1024 * 1024;

pub fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
