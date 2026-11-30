use crate::{CommitTarget, domain::revision_conflict, invalid};

use super::{
    Commit, CommitJob, CommitOutcome, CommitRequest, ConflictChoice, Container, ContainerId, Error,
    FolderPath, Result, Target, Track, Workspace,
};

fn changed_same_name() -> Error {
    invalid("确认的同名文件已变化，请重新提交")
}

impl Workspace {
    pub(super) fn handle_conflict(
        &self,
        job: &mut CommitJob<'_>,
        request: &CommitRequest,
        target: &Target<'_>,
        error: Option<Error>,
        known: bool,
    ) -> Result<CommitOutcome> {
        let pull = matches!(request.on_conflict, ConflictChoice::Pull);
        let current = match target {
            Target::Existing(container) if known || pull => Some((*container).clone()),
            Target::Existing(container) => Some(self.commit_summary(job, &container.container_id)?),
            Target::New(params) => job.remote.find_name(&params.folder, &params.name)?,
        };
        let Some(current) = current else {
            return Err(error.unwrap_or_else(changed_same_name));
        };
        if !matches!(request.on_conflict, ConflictChoice::New)
            && let Some(CommitTarget::SameName { same_name }) = &request.expected_container
            && same_name != &current.container_id
        {
            return Err(changed_same_name());
        }
        if pull {
            let to = matches!(target, Target::New(_)).then(|| request.path.clone());
            return self.pull(job.remote, current.container_id, to);
        }
        let conflict_target = match target {
            Target::Existing(expected) => confirmation(expected, &current)?,
            Target::New(_) => CommitTarget::SameName {
                same_name: current.container_id.clone(),
            },
        };
        if matches!(target, Target::New(_)) {
            if let Some(track) = self.db.track_for_container(&current.container_id)?
                && track.path != *job.local
            {
                let message = format!(
                    "该文件已在工作区追踪为「{}」，请在那里提交",
                    track.path.as_str()
                );
                return Err(Error::CommitConflict(message, conflict_target));
            }
            if self
                .db
                .interrupted_checkout(&current.container_id)?
                .is_some()
            {
                return Err(Error::CheckoutInterrupted);
            }
        }
        if job.file.matches_digest(&current.latest_blake3)? {
            if matches!(job.contents.snapshot, crate::domain::Snapshot::Bundle(_)) {
                crate::zip_bundle::require_bundle_suffix(current.name.as_str())?;
            }
            let id = &current.container_id;
            let latest = job
                .remote
                .detail(id)
                .and_then(|detail| detail.select_version(None));
            let (container, version) = self.record_unavailable(job, id, latest)?;
            if matches!(target, Target::Existing(_)) {
                confirmation(&current, &container)?;
            }
            if current.latest_blake3 != version.blake3
                || matches!(target, Target::New(_))
                    && (current.folder != container.folder
                        || current.name.key() != container.name.key())
            {
                return Err(Error::CommitConflict(
                    "远端文件已更新或移动，请重新提交".into(),
                    conflict_target,
                ));
            }
            job.check_source()?;
            return self.record_commit(job, Commit { container, version });
        }
        if matches!(request.on_conflict, ConflictChoice::Append) {
            let sent = self.send(job, &Target::Existing(&current));
            if matches!(sent, Err(Error::Remote { status: 409, .. }))
                && matches!(request.expected_container, Some(CommitTarget::At { .. }))
            {
                confirmation(&current, &self.commit_summary(job, &current.container_id)?)?;
            }
            return sent;
        }
        let message = error.map_or_else(|| "服务器上已有同名文件".into(), |err| err.to_string());
        Err(Error::CommitConflict(message, conflict_target))
    }

    fn commit_summary(&self, job: &CommitJob<'_>, id: &ContainerId) -> Result<Container> {
        let found = job
            .remote
            .lookup_containers(std::iter::once(id))?
            .remove(id);
        self.record_unavailable(
            job,
            id,
            found.ok_or_else(|| Error::Remote {
                status: 404,
                message: "container not found".into(),
            }),
        )
    }
}

fn confirmation(expected: &Container, current: &Container) -> Result<CommitTarget> {
    let path = current.folder.child(&current.name)?;
    let tracked = current.container_id.clone();
    if current.folder != expected.folder || current.name != expected.name {
        return Err(Error::CommitConflict(
            format!("服务器上的文件已移至「{path}」，请确认新位置"),
            CommitTarget::At { tracked, path },
        ));
    }
    Ok(CommitTarget::At { tracked, path })
}

pub(super) fn moved_error(track: &Track, path: FolderPath) -> Error {
    let message = format!(
        "本地文件仍在「{}」，服务器上的文件已移至「{path}」",
        track.path.as_str()
    );
    let tracked = track.container_id.clone();
    Error::CommitConflict(message, CommitTarget::At { tracked, path })
}

pub(super) fn revision_error(track: &Track, container: &Container) -> Option<Error> {
    let message = if track.version == container.latest_version {
        revision_conflict(track.version, track.baseline_hash(), container)
            .then(|| "远端同号版本内容已变更".into())?
    } else {
        format!(
            "expected version {}, latest is {}",
            track.version, container.latest_version
        )
    };
    Some(Error::Remote {
        status: 409,
        message,
    })
}
