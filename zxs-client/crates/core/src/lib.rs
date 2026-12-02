#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("zxs-client requires x86_64 or aarch64");

mod domain;
mod name_policy;
mod service;
mod store;
mod transport;
mod zip_bundle;

pub use domain::{
    Blake3Hash, Commit, CommitTarget, ConflictReason, Container, ContainerId, ContainerPage,
    Detail, Error, FileName, FileState, Filter, Folder, FolderMove, FolderPath, LocalPath,
    METADATA_LIMIT, NewContainer, NewVersion, Patch, Prune, RecycleFilter, RecycleId, Restore,
    Result, Session, SessionToken, Version, VersionNum, invalid,
};
pub use service::{
    Catalog, Checkout, CheckoutRequest, CheckoutResult, CommitOutcome, CommitRequest,
    ConflictChoice, SyncReport, TreeReport, Workspace,
};
pub use store::workspace_location::{configured_workspace, select_workspace};
pub use store::{Profile, random_hex};
pub use transport::{Remote, TransferDirection, TransferObserver, TransferProgress, UploadFile};
