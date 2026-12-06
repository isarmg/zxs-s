mod commands;
mod progress;
mod ui;

use std::{
    collections::BTreeSet,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::Parser;
use commands::{Cli, Command, RecycleCommand};
use serde::Serialize;
use zxs_core::{
    Catalog, CommitOutcome, ContainerId, FileName, FileState, Filter, Folder, FolderPath,
    METADATA_LIMIT, PathMove, Profile, RecycleFilter, Remote, Restore, Result, TagChanges,
    Workspace, configured_workspace, invalid,
};

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zxs-cli: {error}");
            if error.status() == 409 {
                ExitCode::from(3)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let command = match cli.command {
        Command::Login { server } => {
            let (profile, remote) = Profile::login(&server, &password()?)?;
            close_session(&remote);
            return emit(serde_json::json!({ "server": profile.endpoint }));
        }
        Command::Logout => return Profile::load()?.as_ref().map_or(Ok(()), Profile::clear),
        command => command,
    };
    let root = workspace_path(cli.workspace)?;
    let command = match command {
        Command::Ui => return ui::run(&root),
        Command::Status => return emit_status(&Workspace::open(root)?),
        Command::Untrack { path } => return Workspace::open(root)?.untrack(&path, None),
        command => command,
    };
    let profile = Profile::load()?.ok_or_else(|| invalid("run zxs-cli login first"))?;
    let progress = progress::Terminal::default();
    let remote = profile.remote()?.with_progress(progress.observer());
    let result = execute_remote(&root, &remote, command);
    progress.finish();
    close_session(&remote);
    result
}

fn workspace_path(path: Option<PathBuf>) -> Result<PathBuf> {
    let saved = path.map_or_else(configured_workspace, |path| Ok(Some(path)))?;
    if let Some(path) = saved.or_else(|| std::env::var_os("ZXS_WORKSPACE").map(PathBuf::from)) {
        return Ok(path);
    }
    #[cfg(windows)]
    return commands::default_workspace();
    #[cfg(not(windows))]
    Ok(std::env::current_dir()?)
}

fn close_session(remote: &Remote) {
    if let Err(error) = remote.logout() {
        eprintln!("zxs-cli: 无法结束本次命令的会话 · {error}");
    }
}

fn execute_remote(root: &Path, remote: &Remote, command: Command) -> Result<()> {
    match command {
        Command::InitBundle { path } => emit(Workspace::open(root)?.init_bundle(&path, remote)?),
        Command::Sync(args) => {
            let report = args.run(root, remote)?;
            emit(&report)?;
            sync_outcome(&report)
        }
        Command::SyncDelete(args) => emit(args.run(root, remote)?),

        Command::Refresh => {
            let workspace = Workspace::open(root)?;
            let report = workspace.refresh(remote, false, false)?;
            warn_sync_issues(&report);
            emit_status(&workspace)?;
            sync_outcome(&report)
        }
        Command::Ls {
            folder,
            tag,
            q,
            cursor,
            limit,
        } => emit(Catalog::open(remote, root)?.list(&Filter {
            folder,
            tag,
            q,
            cursor,
            limit,
            ..Filter::default()
        })?),
        Command::Checkout(args) => emit(Workspace::open(root)?.checkout(remote, args.into())?),
        Command::Commit(args) => {
            let result = Workspace::open(root)?.commit(remote, &args.into())?;
            if let CommitOutcome::Committed {
                symlink_warnings, ..
            } = &result
            {
                warn_skipped_links(symlink_warnings);
            }
            emit(result)
        }
        Command::Mkdir { folder } => emit(remote.create_folder(&Folder { folder })?.0),
        Command::MvFolder { from, to } => emit_folder(Workspace::move_folder(
            root,
            remote,
            &PathMove { from, to },
        )?),
        Command::Rmdir { folder, recursive } => {
            emit_folder(remote.delete_folder(&folder, recursive)?)
        }
        Command::Detail { id } => emit(Catalog::open(remote, root)?.detail(&id)?),
        Command::Patch {
            id,
            folder,
            name,
            expected_path,
            tags,
            clear_tags,
        } => {
            if clear_tags || tags.is_some() {
                let observed: BTreeSet<_> = remote.summary(&id)?.tags.into_iter().collect();
                let desired: BTreeSet<_> = tags.into_iter().flatten().collect();
                return emit(remote.edit_tags(
                    &id,
                    &TagChanges {
                        add: &desired - &observed,
                        remove: &observed - &desired,
                    },
                )?);
            }
            move_file(root, remote, &id, folder, name, expected_path)
        }
        Command::Recycle { action } => match action.unwrap_or(RecycleCommand::Ls {
            cursor: None,
            limit: None,
        }) {
            RecycleCommand::Move { id } => emit(remote.recycle_file(&id, None, None)?),
            RecycleCommand::Purge { id: Some(id), .. } => emit(remote.purge(&id)?),
            RecycleCommand::Purge { id: None, .. } => emit(remote.purge_all()?),
            RecycleCommand::Ls { cursor, limit } => {
                emit(Catalog::open(remote, root)?.recycle(&RecycleFilter { cursor, limit })?)
            }
        },
        Command::Restore { id, folder, name } => {
            emit(remote.restore(&id, &Restore { folder, name })?)
        }
        _ => Err(invalid("command does not use a remote server")),
    }
}

fn move_file(
    root: &Path,
    remote: &Remote,
    id: &ContainerId,
    folder: Option<FolderPath>,
    name: Option<FileName>,
    expected_path: Option<FolderPath>,
) -> Result<()> {
    if folder.is_none() && name.is_none() {
        return emit(remote.summary(id)?);
    }
    let from = if let Some(from) = expected_path {
        from
    } else {
        let current = remote.summary(id)?;
        current.folder.child(&current.name)?
    };
    let folder = folder
        .or_else(|| from.parent())
        .ok_or_else(|| invalid("无效的原始路径"))?;
    let name = name.map_or_else(|| FileName::parse(from.basename()), Ok)?;
    let to = folder.child(&name)?;
    let (updated, report) = Workspace::move_file(root, remote, id, &PathMove { from, to })?;
    warn_sync_issues(&report);
    emit(updated)
}

fn emit_folder((folder, report): (Folder, zxs_core::SyncReport)) -> Result<()> {
    warn_sync_issues(&report);
    let Some(tree) = &report.tree else {
        return emit(folder);
    };
    emit(folder_receipt(&folder, &report))?;
    if let Some(failure) = &tree.failure {
        return Err(invalid(format!(
            "{} — {}。未确认完成的文件 {} 个，源目录 {} 个。",
            failure.path, failure.reason, tree.remaining_files, tree.remaining_folders
        )));
    }
    Ok(())
}

fn folder_receipt(folder: &Folder, report: &zxs_core::SyncReport) -> serde_json::Value {
    let mut reply = serde_json::json!({
        "folder": folder.folder, "issues": report.issues, "password_rejected": report.password_rejected
    });
    if let Some(tree) = &report.tree {
        reply["tree"] = serde_json::json!(tree);
    }
    reply
}

fn warn_sync_issues(report: &zxs_core::SyncReport) {
    for issue in &report.issues {
        eprintln!("zxs-cli: {}: {}", issue.path, issue.reason);
    }
}

fn sync_outcome(report: &zxs_core::SyncReport) -> Result<()> {
    if report.issues.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!("同步有 {} 项失败", report.issues.len())))
    }
}

fn emit_status(workspace: &Workspace) -> Result<()> {
    let statuses = workspace.status()?;
    for path in &statuses.bundle_warnings {
        let path = path.as_str();
        let reason = if path.contains('/') {
            "目录与已有文件容器重叠"
        } else {
            "目录包须在数据盘的子目录内创建"
        };
        eprintln!("zxs-cli: 已忽略 {path}/.zxsignore，{reason}");
    }
    for entry in &statuses.entries {
        if entry.remote_missing {
            eprintln!("zxs-cli: {} 的远端容器当前不可用", entry.path.as_str());
        }
        if !entry.remote_missing && matches!(entry.state, FileState::Missing) {
            eprintln!(
                "zxs-cli: {} 已删除或移走。可以重新检出，或用 sync-delete 将原容器移入回收站",
                entry.path.as_str()
            );
        }
    }
    warn_skipped_links(&statuses.symlink_warnings);
    if statuses.truncated {
        eprintln!("zxs-cli: 已显示前 1000 条新增项。请整理剩余文件或初始化目录工作区");
    }
    emit(statuses)
}

fn warn_skipped_links(links: &[String]) {
    for path in links {
        eprintln!("zxs-cli: 已跳过符号链接 {path}");
    }
}

fn emit(data: impl Serialize) -> Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &data)?;
    output.write_all(b"\n").map_err(Into::into)
}

fn password() -> Result<String> {
    if let Ok(password) = std::env::var("ZXS_PASSWORD") {
        return Ok(password);
    }
    if io::stdin().is_terminal() {
        return Err(invalid(
            "provide the password through ZXS_PASSWORD or piped standard input",
        ));
    }
    let mut password = String::new();
    if io::stdin()
        .lock()
        .take(METADATA_LIMIT as u64 + 3)
        .read_line(&mut password)?
        == 0
    {
        return Err(invalid("provide the password on standard input"));
    }
    if password.ends_with('\n') {
        password.pop();
    }
    if password.ends_with('\r') {
        password.pop();
    }
    if password.len() > METADATA_LIMIT {
        return Err(invalid("password metadata exceeds 1 MiB"));
    }
    Ok(password)
}
