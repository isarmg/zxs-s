#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
compile_error!("zxs-server requires x86_64 or aarch64 Linux");

mod api;
mod domain;
mod service;
mod store;
#[cfg(test)]
mod test_support;

use std::{
    fs,
    io::{self, BufRead, IsTerminal, Read},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use clap::{Parser, Subcommand};
use tracing_subscriber::util::SubscriberInitExt;
use zeroize::Zeroizing;

use domain::{Error, METADATA_LIMIT, Result, invalid};
use service::State;
use store::{Config, Store};

#[derive(Parser)]
#[command(version, about = "zxs-s LAN file and version storage")]
struct Args {
    #[arg(long, global = true, env = "ZXS_DATA_DIR", default_value = "zxs-data")]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init,
    ResetPassword,
    Serve {
        #[arg(long)]
        listen: Option<SocketAddr>,
    },
    Verify,
    RebuildIndex,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .finish()
        .init();
    match run(&Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zxs: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<()> {
    if matches!(args.command, Command::Init) {
        return init(&args.data_dir);
    }
    let store = Store::open(&args.data_dir)?;
    let lock = store.lock()?;
    let mut config = store.config()?;
    if matches!(args.command, Command::ResetPassword) {
        config.password_hash = service::password_hash(&password()?)?;
        store.save_config(&config)?;
        println!("Password reset");
        return Ok(());
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(|error| Error::Config(error.to_string()))?;
    match &args.command {
        Command::Serve { listen } => {
            return run_online(State::open(store, config, lock, false)?, *listen, threads);
        }
        Command::Verify => println!("Verified {} versions", service::verify(&store)?),
        Command::RebuildIndex => {
            service::open_index(&store, true)?;
            println!("Index rebuilt");
        }
        Command::Init | Command::ResetPassword => unreachable!(),
    }
    Ok(())
}

fn run_online(state: State, listen: Option<SocketAddr>, threads: usize) -> Result<()> {
    let listen = listen.unwrap_or(state.config().listen);
    let state = Arc::new(state);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(threads)
        .max_blocking_threads(service::BLOCKING_THREADS)
        .build()?;
    let result = runtime.block_on(api::serve(Arc::clone(&state), listen, shutdown()));
    // Keep the disk lock while the runtime waits for blocking I/O and staging cleanup.
    drop(runtime);
    result
}

fn init(data: &Path) -> Result<()> {
    fs::create_dir_all(data)?;
    let store = Store::open(data)?;
    store.initialize_system()?;
    let _lock = store.lock()?;
    if store.paths.config().try_exists()? {
        return Err(Error::Conflict(
            "storage has already been initialized".into(),
        ));
    }
    let system = store.paths.system();
    if system.join("prepare/pending.json").try_exists()? {
        return Err(invalid(
            "finish offline preparation before initializing this library",
        ));
    }
    let resuming = system
        .join("config.tmp")
        .symlink_metadata()
        .is_ok_and(|m| m.is_file());
    for entry in fs::read_dir(&system)? {
        let entry = entry?;
        let name = entry.file_name();
        let known = match name.to_str() {
            Some(".lock" | "config.tmp") => entry.file_type()?.is_file(),
            Some("prepare" | "originals") => {
                store.require_directory(&entry.path())?;
                true
            }
            Some(
                "index.sqlite" | "index.sqlite-wal" | "index.sqlite-shm" | "index.sqlite-journal",
            ) if resuming => entry.file_type()?.is_file(),
            Some("recycle" | "inflight" | "staging") if resuming => {
                store.require_directory(&entry.path())?;
                fs::read_dir(entry.path())?.next().transpose()?.is_none()
            }
            _ => false,
        };
        if !known {
            return Err(invalid(
                "unrecognized storage in .zxs; choose a fresh library directory",
            ));
        }
    }
    let config = Config {
        listen: SocketAddr::from(([0, 0, 0, 0], 7738)),
        password_hash: service::password_hash(&password()?)?,
    };
    let live = store.live_tree()?;
    let pending_config = store.stage_config(&config)?;
    store::sync(&system)?;
    if !store.paths.recycle().try_exists()? {
        fs::create_dir(store.paths.recycle())?;
    }
    service::initialize_index(&store, &live)?;
    store::rename(&pending_config, &store.paths.config())?;
    println!("Storage initialized");
    Ok(())
}

fn password() -> Result<Zeroizing<String>> {
    if let Ok(password) = std::env::var("ZXS_PASSWORD") {
        return Ok(Zeroizing::new(password));
    }
    if io::stdin().is_terminal() {
        return Err(invalid(
            "provide the password through ZXS_PASSWORD or piped standard input",
        ));
    }
    let mut password = Zeroizing::new(String::new());
    if io::stdin()
        .lock()
        .take(METADATA_LIMIT as u64 + 3)
        .read_line(&mut password)?
        == 0
    {
        return Err(invalid("provide the password on standard input"));
    }
    let line = password.strip_suffix('\n').unwrap_or(&password);
    let length = line.strip_suffix('\r').unwrap_or(line).len();
    password.truncate(length);
    if password.len() > METADATA_LIMIT {
        return Err(invalid("password metadata exceeds 1 MiB"));
    }
    Ok(password)
}

async fn shutdown() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut sigterm) => {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = sigterm.recv() => {} }
        }
        Err(error) => {
            tracing::warn!(%error, "SIGTERM handler unavailable");
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
