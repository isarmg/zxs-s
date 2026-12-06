use crate::{CommitTarget, ConflictReason, domain::revision_conflict, invalid};

use super::{
    Commit, CommitJob, CommitOutcome, CommitRequest, ConflictChoice, Container, ContainerId, Error,
    FolderPath, Result, Target, Track, Workspace,
};

fn changed_same_name() -> Error {
    invalid("确认的同名文件已变化，请重新提交")
}

pub(super) enum Source {
    Preflight(Error),
    NameConfirmation,
    Upload(Error),
}

impl Workspace {
    pub(super) fn handle_conflict(
        &self,
        mut job: CommitJob<'_>,
        request: &CommitRequest,
        target: &Target<'_>,
        source: Source,
    ) -> Result<CommitOutcome> {
        let pull = matches!(request.on_conflict, ConflictChoice::Pull);
        let new_target = matches!(target, Target::New(_));
        // Preflight already has a summary. A rejected upload may require a new lookup.
        let reuse_summary = pull || matches!(source, Source::Preflight(_));
        let current = match target {
            Target::Existing(container) if reuse_summary => Some((*container).clone()),
            Target::Existing(container) => {
                Some(self.commit_summary(&job, &container.container_id)?)
            }
            Target::New(params) => job.remote.find_name(&params.folder, &params.name)?,
        };
        let error = match source {
            Source::Preflight(error) | Source::Upload(error) => Some(error),
            Source::NameConfirmation => None,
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
            let to = new_target.then(|| request.path.clone());
            return self.pull(job.remote, current.container_id, to);
        }
        let conflict_target = match target {
            Target::Existing(expected) => confirmation(expected, &current)?,
            Target::New(_) => CommitTarget::SameName {
                same_name: current.container_id.clone(),
            },
        };
        if new_target {
            if let Some(track) = self.db.track_for_container(&current.container_id)?
                && track.path != *job.local
            {
                let message = format!(
                    "该文件已在工作区追踪为「{}」，请在那里提交",
                    track.path.as_str()
                );
                return Err(Error::CommitConflict(message, conflict_target));
            }
            if job
                .checkouts
                .iter()
                .any(|entry| entry.container_id == current.container_id)
            {
                return Err(Error::CheckoutInterrupted);
            }
        }
        if job.contents.file.matches_digest(&current.latest_blake3)? {
            if matches!(job.contents.snapshot, crate::domain::Snapshot::Bundle(_)) {
                crate::zip_bundle::require_bundle_suffix(current.name.as_str())?;
            }
            let id = &current.container_id;
            let detail = self.record_unavailable(&job, id, job.remote.detail(id))?;
            let (container, version) = detail
                .select_version(None)
                .map_err(|_| invalid("服务器返回的历史回执缺少最新版本"))?;
            if !new_target {
                confirmation(&current, &container)?;
            }
            if current.latest_blake3 != version.blake3
                || new_target
                    && (current.folder != container.folder || current.name != container.name)
            {
                return Err(Error::CommitConflict(
                    "远端文件已更新或移动，请重新提交".into(),
                    conflict_target,
                ));
            }
            job.check_source()?;
            let receipt = Commit { container, version };
            if !job.contents.file.matches_receipt(&receipt) {
                return Err(invalid("服务器返回的历史回执与提交内容不一致"));
            }
            return self.record_commit(job, receipt);
        }
        if matches!(request.on_conflict, ConflictChoice::Append) {
            let sent = self.send(&mut job, &Target::Existing(&current));
            if matches!(&sent, Err(error) if error.conflict_reason() == Some(ConflictReason::PathChanged))
                && matches!(request.expected_container, Some(CommitTarget::At { .. }))
            {
                confirmation(&current, &self.commit_summary(&job, &current.container_id)?)?;
            }
            return self.record_commit(job, sent?);
        }
        let message = error.map_or_else(|| "服务器上已有同名文件".into(), |err| err.to_string());
        Err(Error::CommitConflict(message, conflict_target))
    }

    fn commit_summary(&self, job: &CommitJob<'_>, id: &ContainerId) -> Result<Container> {
        self.record_unavailable(job, id, job.remote.summary(id))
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

pub(super) fn preflight(
    track: &Track,
    container: &Container,
    request: &CommitRequest,
) -> Result<Option<Error>> {
    let path = container.folder.child(&container.name)?;
    if let Some(CommitTarget::At { path: expected, .. }) = &request.expected_container
        && matches!(request.on_conflict, ConflictChoice::Append)
        && &path != expected
    {
        return Err(moved_error(track, path));
    }
    if track.mirrored && track.path.as_str() != &path.as_str()[1..] {
        let error = moved_error(track, path);
        return match request.on_conflict {
            ConflictChoice::Stop => Err(error),
            _ => Ok(Some(error)),
        };
    }
    Ok(revision_error(track, container))
}

fn moved_error(track: &Track, path: FolderPath) -> Error {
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
    Some(Error::RemoteConflict {
        reason: ConflictReason::VersionChanged,
        message,
    })
}
