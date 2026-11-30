use std::{net::SocketAddr, sync::Arc, time::Duration};

use super::{Error, Result, State, password_hash};
use crate::{
    domain::{Filter, invalid},
    store::Config,
    test_support::TestDir,
};

const PASSWORD: &str = "local-test-password";

fn setup(root: &TestDir) -> Result<Arc<State>> {
    let store = root.store()?;
    let config = Config {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        recycle_dir: store.paths.recycle.clone(),
        password_hash: password_hash(PASSWORD)?,
        data_disks: store.paths.data_disks.clone(),
        recycle_disks: store.paths.recycle_disks.clone(),
    };
    store.save_config(&config)?;
    Ok(Arc::new(State::open(
        store.clone(),
        config,
        store.lock()?,
        true,
    )?))
}

#[tokio::test]
async fn restart_revokes_sessions() -> Result<()> {
    let root = TestDir::create()?;
    let state = setup(&root)?;
    let first = Arc::clone(&state).login(PASSWORD.to_owned().into()).await?;
    let second = Arc::clone(&state).login(PASSWORD.to_owned().into()).await?;
    assert_ne!(first.token, second.token);
    state.authorize(&first.token)?;
    state.logout(&first.token)?;
    assert!(matches!(
        state.logout(&first.token),
        Err(Error::Unauthorized)
    ));
    state.authorize(&second.token)?;
    let store = state.store.clone();
    drop(state);
    let state = Arc::new(State::open(
        store.clone(),
        store.config()?,
        store.lock()?,
        true,
    )?);
    assert!(matches!(
        state.authorize(&second.token),
        Err(Error::Unauthorized)
    ));
    state.login(PASSWORD.to_owned().into()).await?;
    Ok(())
}

#[test]
fn queued_login_leaves_the_blocking_worker_free() -> Result<()> {
    let root = TestDir::create()?;
    let state = setup(&root)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()?
        .block_on(async {
            let guard = state.password_check.lock().await;
            let mut queued = std::pin::pin!(Arc::clone(&state).login(PASSWORD.to_owned().into()));
            tokio::select! {
                biased;
                _ = &mut queued => return Err(invalid("login skipped its queue")),
                () = std::future::ready(()) => {}
            }
            let reading = Arc::clone(&state);
            let read = tokio::task::spawn_blocking(move || reading.list(&Filter::default()));
            let result = tokio::time::timeout(Duration::from_secs(3), read).await;
            drop(guard);
            result.map_err(|_| invalid("queued login blocked an unrelated read"))???;
            state.authorize(&queued.await?.token)
        })
}
