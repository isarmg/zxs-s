use serde::Deserialize;
use serde_json::{Value, json};
use zxs_core::{
    Catalog, ContainerId, FileName, Filter, FolderMove, FolderPath, Patch, Profile, RecycleFilter,
    RecycleId, Remote, Restore, Result, TransferObserver, Workspace, invalid, select_workspace,
};

use super::{
    Reply, Ui, check_current_profile, json_input, json_response, open_target, read_header,
};
use crate::commands::{CheckoutArgs, CommitArgs, SyncArgs, SyncDeleteArgs};
use std::path::{Path, PathBuf};
use tiny_http::Request;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Session,
    Login {
        server: String,
        password: String,
    },
    Logout,
    List {
        filter: Filter,
    },
    MoveFolder {
        from: FolderPath,
        folder: FolderPath,
        name: FileName,
    },
    DeleteFolder {
        folder: FolderPath,
        recursive: bool,
    },
    Detail {
        id: ContainerId,
    },
    RecycleList {
        filter: RecycleFilter,
    },
    Purge {
        id: Option<RecycleId>,
    },
    Recycle {
        id: ContainerId,
    },
    Restore {
        id: RecycleId,
        patch: Restore,
    },
    Patch {
        id: ContainerId,
        patch: Patch,
    },
    BrowseWorkspace {
        directory: PathBuf,
    },
    SearchWorkspace {
        query: String,
    },
    SelectWorkspace {
        path: PathBuf,
    },
    Sync(SyncArgs),
    SyncDelete(SyncDeleteArgs),
    Untrack {
        path: PathBuf,
        id: ContainerId,
    },
    Checkout(CheckoutArgs),
    Commit(CommitArgs),
    CommitDirectory {
        directory: PathBuf,
    },
    InitBundle {
        path: PathBuf,
    },
    Open {
        path: PathBuf,
    },
}

pub fn api(state: &Ui, request: &mut Request, observer: Option<TransferObserver>) -> Result<Reply> {
    let action: Action = json_input(request)?;
    let target = read_header(request, "x-zxs-target");
    if let Action::SelectWorkspace { path } = action {
        let mut root = state
            .root
            .write()
            .map_err(|error| invalid(error.to_string()))?;
        let profile = state.targeted_profile(&root, target)?;
        *root = select_workspace(&path)?;
        return Ok(json_response(&info(state, &root, profile.as_ref())));
    }
    let workspace_root = state
        .root
        .read()
        .map_err(|error| invalid(error.to_string()))?;
    let root = workspace_root.as_path();
    let profile = match &action {
        Action::Session => return Ok(json_response(&info(state, root, Profile::load()?.as_ref()))),
        Action::Login { server, password } => {
            let mut auth = state.lock_auth()?;
            let _ = state.targeted_profile(root, target)?;
            let connected = Profile::login(server, password)?;
            let session = info(state, root, Some(&connected.0));
            if let Some((_, previous)) = auth.replace(connected) {
                let _ = previous.logout();
            }
            return Ok(json_response(&session));
        }
        _ => state.targeted_profile(root, target)?,
    };
    if matches!(action, Action::Logout) {
        return Ok(json_response(&logout(state, root, profile.as_ref())?));
    }
    // An admitted action keeps its original root even if another tab switches workspaces.
    let root = workspace_root.clone();
    drop(workspace_root);
    let root = root.as_path();
    let result = match action {
        Action::BrowseWorkspace { directory } => serialize(Workspace::browse_at(root, &directory)?),
        Action::SearchWorkspace { query } => serialize(Workspace::search_files(root, &query)?),
        Action::Untrack { path, id } => {
            Workspace::open(root)?.untrack(&path, Some(&id))?;
            Ok(json!({}))
        }
        Action::Open { path } => {
            let path = Workspace::local_path(root, &path)?;
            if !path.exists() {
                return Err(invalid("local path does not exist"));
            }
            open_target(&path).map(|()| json!({}))
        }
        action => with_remote(
            &state.remote(profile)?.with_progress(observer),
            root,
            action,
        ),
    }?;
    Ok(json_response(&result))
}

fn logout(state: &Ui, root: &Path, profile: Option<&Profile>) -> Result<Value> {
    let mut auth = state.lock_auth()?;
    check_current_profile(profile)?;
    if let Some(profile) = profile {
        profile.clear()?;
    }
    if auth.as_ref().map(|(profile, _)| profile) == profile
        && let Some((_, remote)) = auth.take()
    {
        let _ = remote.logout();
    }
    Ok(info(state, root, None))
}

fn with_remote(remote: &Remote, root: &Path, action: Action) -> Result<Value> {
    match action {
        Action::InitBundle { path } => {
            let path = Workspace::open(root)?.init_bundle(&path, remote)?;
            Ok(json!({ "path": path }))
        }
        Action::Sync(args) => serialize(args.run(root, remote)?),
        Action::SyncDelete(args) => serialize(args.run(root, remote)?),
        Action::Checkout(args) => serialize(Workspace::open(root)?.checkout(remote, args.into())?),
        Action::Commit(args) => serialize(Workspace::open(root)?.commit(remote, &args.into())?),
        Action::CommitDirectory { directory } => {
            serialize(Workspace::open(root)?.commit_directory(remote, &directory)?)
        }
        Action::MoveFolder { from, folder, name } => {
            let to = folder.child(&name)?;
            let (moved, report) = Workspace::move_folder(root, remote, &FolderMove { from, to })?;
            Ok(json!({
                "folder": moved.folder,
                "issues": report.issues,
                "password_rejected": report.password_rejected,
            }))
        }
        Action::Patch { id, patch } => {
            let (container, report) = Workspace::patch_file(root, remote, &id, &patch)?;
            Ok(json!({ "container": container, "issues": report.issues }))
        }
        Action::Recycle { id } => serialize(remote.recycle_file(&id, None)?),
        Action::Purge { id } => serialize(remote.purge(id.as_ref())?),
        Action::DeleteFolder { folder, recursive } => {
            serialize(remote.delete_folder(&folder, recursive)?)
        }
        Action::Restore { id, patch } => {
            let (restored, report) = Workspace::restore_file(root, remote, &id, &patch)?;
            Ok(json!({ "container": restored, "issues": report.issues }))
        }
        Action::List { filter } => serialize(Catalog::open(remote, Some(root))?.list(&filter)?),
        Action::Detail { id } => serialize(remote.detail(&id)?),
        Action::RecycleList { filter } => {
            serialize(Catalog::open(remote, Some(root))?.recycle(&filter)?)
        }
        _ => Err(invalid("unsupported UI action")),
    }
}

fn info(state: &Ui, root: &Path, profile: Option<&Profile>) -> Value {
    json!({
        "workspace": display_path(root),
        "workspace_name": root.file_name().map(|name| name.to_string_lossy()),
        "server": profile.map(|p| &p.endpoint),
        "target": state.target(root, profile),
    })
}

fn display_path(path: &Path) -> String {
    #[cfg(windows)]
    let ordinary = super::shell_path(path);
    #[cfg(windows)]
    let path = ordinary.as_deref().unwrap_or(path);
    path.to_string_lossy().into_owned()
}

fn serialize(value: impl serde::Serialize) -> Result<Value> {
    Ok(serde_json::to_value(value)?)
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        hash::RandomState,
        process::Command,
        sync::{Mutex, RwLock},
    };
    use zxs_core::{Error, random_hex};

    use super::*;
    use crate::ui::{Access, progress::Transfers};

    #[test]
    fn queued_old_actions_preserve_the_new_connection() -> Result<()> {
        const FIXTURE: &str = "ZXS_CLI_TEST_PROFILE";
        if let Some(root) = env::var_os(FIXTURE) {
            assert_eq!(env::var_os("ZXS_CONFIG_DIR"), Some(root.clone()));
            return check_queued_actions(Path::new(&root));
        }

        // The child gets a private profile without mutating this process's environment.
        let root = env::temp_dir().join(format!("zxs-ui-{}", random_hex::<8>()?));
        fs::create_dir(&root)?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "ui::actions::tests::queued_old_actions_preserve_the_new_connection",
            ])
            .env(FIXTURE, &root)
            .env("ZXS_CONFIG_DIR", &root)
            .output();
        let checked = root.join("checked").is_file();
        fs::remove_dir_all(root)?;
        let output = output?;
        assert!(
            output.status.success() && checked,
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn check_queued_actions(root: &Path) -> Result<()> {
        let write_profile = |endpoint: &str| {
            let content = json!({"endpoint": endpoint, "password": "fixture-only"});
            fs::write(root.join("profile.json"), content.to_string())
        };
        write_profile("http://127.0.0.1:1")?;
        let old = Profile::load()?.ok_or_else(|| invalid("missing fixture profile"))?;
        write_profile("http://127.0.0.1:2")?;
        let new = Profile::load()?.ok_or_else(|| invalid("missing fixture profile"))?;
        let state = Ui {
            root: RwLock::new(root.into()),
            address: ([127, 0, 0, 1], 2).into(),
            access: Access::new(2)?.0,
            auth: Mutex::new(Some((new.clone(), new.remote()?))),
            targets: RandomState::new(),
            transfers: Transfers::default(),
        };
        assert!(matches!(
            state.remote(Some(old.clone())),
            Err(Error::LocalConflict(_))
        ));
        assert!(matches!(
            logout(&state, root, Some(&old)),
            Err(Error::LocalConflict(_))
        ));
        assert!(Profile::load()?.as_ref() == Some(&new));
        assert!(
            state
                .lock_auth()?
                .as_ref()
                .is_some_and(|(profile, remote)| {
                    profile == &new && remote.endpoint() == new.endpoint
                })
        );
        fs::write(root.join("checked"), [])?;
        Ok(())
    }
}
