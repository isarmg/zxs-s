use serde::Deserialize;
use serde_json::{Value, json};
use zxs_core::{
    Catalog, ContainerId, FileName, Filter, FolderMove, FolderPath, Patch, Profile, Prune,
    RecycleFilter, RecycleId, Remote, Restore, Result, TransferObserver, VersionNum, Workspace,
    invalid, select_workspace,
};

use super::{
    Reply, Ui, check_current_profile, json_input, json_response, open_target, read_header,
    target_changed,
};
use crate::commands::{CheckoutArgs, CommitArgs, SyncArgs, SyncDeleteArgs};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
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
    Summary {
        id: ContainerId,
    },
    Prune {
        id: ContainerId,
        prune: Prune,
    },
    RecycleList {
        filter: RecycleFilter,
    },
    RecycleIds,
    Purge {
        id: RecycleId,
    },
    Recycle {
        id: ContainerId,
        expected_version: VersionNum,
        expected_path: FolderPath,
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
        let mut root = state.lock_root_mut()?;
        let profile = state.targeted_profile(&root, target)?;
        let selected = select_workspace(&path)?;
        if *root != selected {
            *root = selected;
            state.retire_target();
        }
        return Ok(json_response(&info(state, &root, profile.as_ref())));
    }
    if let Action::Login { server, password } = action {
        return Ok(json_response(&login(state, target, &server, &password)?));
    }
    if matches!(action, Action::Logout) {
        let workspace_root = state.lock_root_mut()?;
        let profile = state.targeted_profile(&workspace_root, target)?;
        let (session, retired) = logout(state, &workspace_root, profile.as_ref())?;
        drop(workspace_root);
        revoke(retired);
        return Ok(json_response(&session));
    }
    let workspace_root = state.lock_root()?;
    if matches!(action, Action::Session) {
        return Ok(json_response(&info(
            state,
            &workspace_root,
            Profile::load()?.as_ref(),
        )));
    }
    let profile = state.targeted_profile(&workspace_root, target)?;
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

fn login(state: &Ui, target: Option<&str>, server: &str, password: &str) -> Result<Value> {
    let attempt = Arc::new(());
    let expected = {
        let root = state.lock_root()?;
        let mut auth = state.lock_auth()?;
        let profile = state.targeted_profile(&root, target)?;
        auth.pending = Some(Arc::clone(&attempt));
        profile
    };
    let candidate = Profile::prepare_login(server, password);
    let mut retired = candidate.as_ref().ok().map(|(_, remote)| remote.clone());
    let result = (|| {
        let root = state.lock_root_mut()?;
        let mut auth = state.lock_auth()?;
        let current = auth
            .pending
            .as_ref()
            .is_some_and(|id| Arc::ptr_eq(id, &attempt));
        if !current || state.targeted_profile(&root, target)? != expected {
            return Err(target_changed());
        }
        auth.pending = None;
        let connected = candidate?;
        connected.0.save_login(&connected.1)?;
        state.retire_target();
        let session = info(state, &root, Some(&connected.0));
        retired = auth.connected.replace(connected).map(|(_, remote)| remote);
        Ok(session)
    })();
    revoke(retired);
    result
}

fn logout(state: &Ui, root: &Path, profile: Option<&Profile>) -> Result<(Value, Option<Remote>)> {
    let mut auth = state.lock_auth()?;
    check_current_profile(profile)?;
    auth.pending = None;
    if let Some(profile) = profile {
        profile.clear()?;
        state.retire_target();
    }
    let retired = auth.connected.take().map(|(_, remote)| remote);
    Ok((info(state, root, None), retired))
}

fn revoke(remote: Option<Remote>) {
    if let Some(remote) = remote {
        let _ = remote.logout();
    }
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
            let (folder, report) = Workspace::move_folder(root, remote, &FolderMove { from, to })?;
            Ok(crate::folder_receipt(&folder, &report))
        }
        Action::Patch { id, patch } => {
            let (container, report) = Workspace::patch_file(root, remote, &id, &patch)?;
            Ok(json!({ "container": container, "issues": report.issues }))
        }
        Action::Recycle {
            id,
            expected_version,
            expected_path,
        } => serialize(remote.recycle_file(&id, Some(expected_version), Some(&expected_path))?),
        Action::RecycleIds => serialize(remote.recycle_ids()?),
        Action::Purge { id } => serialize(remote.purge(&id)?),
        Action::DeleteFolder { folder, recursive } => {
            let (folder, report) = remote.delete_folder(&folder, recursive)?;
            if !recursive {
                return serialize(folder);
            }
            Ok(crate::folder_receipt(&folder, &report))
        }
        Action::Restore { id, patch } => {
            Ok(json!({ "container": remote.restore(&id, &patch)?, "issues": [] }))
        }
        Action::List { filter } => serialize(Catalog::open(remote, root)?.list(&filter)?),
        Action::Detail { id } => serialize(remote.detail(&id)?),
        Action::Summary { id } => serialize(remote.summary(&id)?),
        Action::Prune { id, prune } => serialize(remote.prune(&id, &prune)?),
        Action::RecycleList { filter } => serialize(Catalog::open(remote, root)?.recycle(&filter)?),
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
    use crate::ui::{Access, Auth, progress::Transfers};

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
            auth: Mutex::new(Auth {
                connected: Some((new.clone(), new.remote()?)),
                pending: None,
            }),
            targets: RandomState::new(),
            target_generation: std::sync::atomic::AtomicU64::new(0),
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
                .connected
                .as_ref()
                .is_some_and(|(profile, remote)| {
                    profile == &new && remote.endpoint() == new.endpoint
                })
        );
        fs::write(root.join("checked"), [])?;
        Ok(())
    }
}
