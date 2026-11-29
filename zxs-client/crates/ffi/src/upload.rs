use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zxs_core::{
    Commit, Container, ContainerId, Error, FileName, FolderPath, NewContainer, NewVersion, Remote,
    Result, TransferObserver, UploadFile,
};

use super::{Connection, backup::Photo};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommitFile {
    connection: Connection,
    file: PathBuf,
    target: Target,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    New {
        folder: FolderPath,
        name: String,
        #[serde(default)]
        tags: Vec<String>,
    },
    Version {
        container_id: ContainerId,
        params: NewVersion,
    },
    Photo(Photo),
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum Outcome {
    Committed {
        commit: Commit,
    },
    AlreadyPresent {
        current: Container,
    },
    Conflict {
        current: Container,
    },
    #[serde(rename = "conflict")]
    RenameConflict {
        message: String,
    },
}

impl CommitFile {
    pub(super) fn run(self, progress: Option<TransferObserver>) -> Result<Value> {
        let remote = self.connection.open()?.with_progress(progress);
        let mut file = UploadFile::open(&self.file)?;
        let outcome = match self.target {
            Target::New { folder, name, tags } => match FileName::parse(name) {
                Ok(name) => create(&remote, &mut file, folder, name, tags),
                Err(_) => Ok(invalid_name()),
            },
            Target::Version {
                container_id,
                params,
            } => {
                let result = remote.append(&container_id, &params, &mut file);
                let lookup = || {
                    let current = remote.summary(&container_id)?;
                    let path = current.folder.child(&current.name)?;
                    Ok((path == params.expected_path).then_some(current))
                };
                match finish(&mut file, result, lookup) {
                    Err(Error::Remote { status: 404, .. }) => Ok(Outcome::RenameConflict {
                        message: "当前找不到原文件，请另存为新文件。".into(),
                    }),
                    result => result,
                }
            }
            Target::Photo(photo) => photo.upload(&remote, &mut file),
        }
        .map_err(|error| match error {
            Error::Remote { status: 404, .. } => Error::Remote {
                status: 404,
                message: "目标目录已被移动或删除，请刷新列表并重新选择目录。".into(),
            },
            error => error,
        })?;
        Ok(serde_json::to_value(outcome)?)
    }
}

pub(super) fn invalid_name() -> Outcome {
    Outcome::RenameConflict {
        message: "文件名无效，请改名另存。".into(),
    }
}

pub(super) fn create(
    remote: &Remote,
    file: &mut UploadFile,
    folder: FolderPath,
    name: FileName,
    tags: Vec<String>,
) -> Result<Outcome> {
    let params = NewContainer {
        folder,
        name,
        tags,
        require_folder: true,
    };
    let result = remote.create(&params, file);
    finish(file, result, || {
        remote.find_name(&params.folder, &params.name)
    })
}

fn finish(
    file: &mut UploadFile,
    result: Result<Commit>,
    lookup: impl FnOnce() -> Result<Option<Container>>,
) -> Result<Outcome> {
    match result {
        Ok(commit) => Ok(Outcome::Committed { commit }),
        Err(error @ Error::Remote { status: 409, .. }) => Ok(match lookup()? {
            Some(current) if file.matches_digest(&current.latest_blake3)? => {
                Outcome::AlreadyPresent { current }
            }
            Some(current) => Outcome::Conflict { current },
            None => Outcome::RenameConflict {
                message: format!("{error}。请刷新列表并重新选择目标，或改名另存。"),
            },
        }),
        Err(error) => Err(error),
    }
}
