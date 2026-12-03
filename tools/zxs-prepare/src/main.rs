#[cfg(feature = "full")]
mod build;
#[cfg(feature = "full")]
mod bundle;
mod disk;
mod paths;
#[cfg(feature = "full")]
mod web;

use std::{io, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

fn invalid(message: impl Into<String>) -> Error {
    io::Error::other(message.into()).into()
}

#[cfg(feature = "full")]
fn identifier(time: Option<std::time::Duration>) -> Result<String> {
    use std::fmt::Write as _;

    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| invalid(error.to_string()))?;
    if let Some(time) = time {
        bytes[..6].copy_from_slice(&time.as_millis().to_be_bytes()[10..]);
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
    }
    let mut id = String::with_capacity(32);
    for byte in bytes {
        write!(&mut id, "{byte:02x}")?;
    }
    Ok(id)
}

#[derive(Parser)]
#[command(version, about = "将普通文件和目录转换为单盘 zxs-s 文件库")]
#[cfg_attr(
    feature = "full",
    command(after_help = "不带参数时打开本机浏览器界面。")
)]
#[cfg_attr(not(feature = "full"), command(subcommand_required = true))]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 读取文件库状态和当前目录的项目，以 JSON 输出。
    Scan {
        root: PathBuf,
        #[arg(long, default_value = "")]
        within: String,
    },
    /// 将目录里的原件转换为文件容器。可重复指定要单独打成 ZIP 的相对路径。
    #[cfg(feature = "full")]
    Prepare {
        root: PathBuf,
        #[arg(long, value_name = "RELATIVE_PATH")]
        bundle: Vec<String>,
    },
    /// 按已保存的记录完成文件转换。
    Resume { root: PathBuf },
    /// 打开本机浏览器界面。
    #[cfg(feature = "full")]
    Ui,
}

fn run(command: Command) -> Result<()> {
    let text = match command {
        Command::Scan { root, within } => {
            serde_json::to_string_pretty(&disk::scan(&root, &within)?)?
        }
        #[cfg(feature = "full")]
        Command::Prepare { root, bundle } => {
            serde_json::to_string_pretty(&disk::prepare(&root, &bundle)?)?
        }
        Command::Resume { root } => serde_json::to_string_pretty(&disk::resume(&root)?)?,
        #[cfg(feature = "full")]
        Command::Ui => return web::run(),
    };
    println!("{text}");
    Ok(())
}

fn main() -> ExitCode {
    let result = match Args::parse().command {
        Some(command) => run(command),
        #[cfg(feature = "full")]
        None => web::run(),
        #[cfg(not(feature = "full"))]
        None => Err(invalid("请指定子命令")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zxs-prepare: {error}");
            ExitCode::FAILURE
        }
    }
}
