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
    io::{self, BufRead, IsTerminal, Read},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

use clap::{Parser, Subcommand};
use tracing_subscriber::util::SubscriberInitExt;
use zeroize::Zeroizing;

use domain::{Error, METADATA_LIMIT, Result, invalid};
use service::State;
use store::{Layout, Store};

#[derive(Parser)]
#[command(version, about = "zxs-s LAN file and version storage")]
struct Args {
    /// Library root containing the data and recycle disks.
    #[arg(long, global = true, env = "ZXS_DATA_DIR", default_value = "zxs-data")]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    ResetPassword,
    #[command(flatten)]
    Online(OnlineCommand),
}

/// Commands that discover the currently mounted disks.
#[derive(Subcommand)]
enum OnlineCommand {
    Serve {
        #[arg(long)]
        listen: Option<SocketAddr>,
    },
    Verify,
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
    let command = match &args.command {
        Command::ResetPassword => None,
        Command::Online(command) => Some(command),
    };
    let mut store = Store {
        paths: Layout::new(args.data_dir.canonicalize()?),
    };
    let lock = store.lock()?;
    let mut config = store.config()?;
    let Some(command) = command else {
        let _lock = lock;
        config.password_hash = service::password_hash(&password()?)?;
        store.save_config(&config)?;
        println!("Password reset");
        return Ok(());
    };
    store.discover_disks()?;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(|error| Error::Config(error.to_string()))?;
    match command {
        OnlineCommand::Serve { listen } => {
            return run_online(State::open(store, config, lock)?, *listen, threads);
        }
        OnlineCommand::Verify => {
            let count = service::verify(&store)?;
            for (label, disks) in [
                ("Data disks", &store.paths.data_disks),
                ("Recycle disks", &store.paths.recycle_disks),
            ] {
                let names = disks
                    .iter()
                    .map(|disk| disk.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "{label}: {}",
                    if names.is_empty() { "(none)" } else { &names }
                );
            }
            println!("Verified {count} versions");
        }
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
