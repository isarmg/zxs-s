#[cfg(feature = "full")]
mod build;
#[cfg(feature = "full")]
mod bundle;
mod disk;
#[cfg(all(feature = "full", target_os = "linux"))]
mod disk_marker;
#[cfg(all(feature = "full", target_os = "linux"))]
mod library;
#[cfg(feature = "full")]
mod metadata;
mod paths;
#[cfg(all(feature = "full", target_os = "linux"))]
mod prune;
#[cfg(feature = "full")]
mod web;

use std::{io, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

fn invalid(message: impl Into<String>) -> Error {
    io::Error::other(message.into()).into()
}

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
#[command(version, about = "准备 zxs-s 数据盘及回收盘，离线维护数据盘")]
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
    /// 读取磁盘状态和当前目录的项目，以 JSON 输出。
    Scan {
        disk: PathBuf,
        #[arg(long, default_value = "")]
        within: String,
    },
    /// 为已有且为空的目录写入盘身份。
    Init {
        disk: PathBuf,
        #[arg(long, value_enum)]
        kind: disk::DiskKind,
    },
    /// 用已准备的数据盘和回收盘初始化服务端库。
    #[cfg(all(feature = "full", target_os = "linux"))]
    InitLibrary {
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        recycle_dir: PathBuf,
    },
    /// 原地准备已有数据盘。可重复指定要单独打成 ZIP 的相对路径。
    #[cfg(feature = "full")]
    Prepare {
        disk: PathBuf,
        /// 服务端数据根下的挂载目录名，默认使用所选目录名。
        #[arg(long)]
        mount_name: Option<String>,
        #[arg(long, value_name = "RELATIVE_PATH")]
        bundle: Vec<String>,
    },
    /// 完成已写入切换记录的磁盘准备。
    Resume { disk: PathBuf },
    /// 服务停止时移除指定容器中早于保留版本的历史。
    #[cfg(all(feature = "full", target_os = "linux"))]
    Prune {
        /// 已准备的数据盘根目录。
        disk: PathBuf,
        /// 相对于磁盘根目录的容器路径。
        container: String,
        /// 保留的最早版本号，必须存在于此容器。
        #[arg(long, required_unless_present_any = ["renumber", "inspect"], conflicts_with = "inspect")]
        retain_from: Option<u32>,
        /// 将保留版本从 v1 连续编号。编号变更后会生成新的容器 ID。
        #[arg(long, conflicts_with = "inspect")]
        renumber: bool,
        /// 确认目标的容器 ID。裁剪和重新编号一起执行时必填。
        #[arg(long, conflicts_with = "inspect")]
        expected_id: Option<String>,
        /// 读取容器 ID 和磁盘版本，不作修改。
        #[arg(long)]
        inspect: bool,
    },
    /// 打开本机浏览器界面。
    #[cfg(feature = "full")]
    Ui,
}

fn run(command: Command) -> Result<()> {
    let text = match command {
        Command::Scan { disk, within } => {
            serde_json::to_string_pretty(&disk::scan(&disk, &within)?)?
        }
        Command::Init { disk, kind } => serde_json::to_string_pretty(&disk::init(&disk, kind)?)?,
        #[cfg(all(feature = "full", target_os = "linux"))]
        Command::InitLibrary {
            data_dir,
            recycle_dir,
        } => {
            library::init(&data_dir, &recycle_dir)?;
            "Storage initialized".to_owned()
        }
        #[cfg(feature = "full")]
        Command::Prepare {
            disk,
            mount_name,
            bundle,
        } => serde_json::to_string_pretty(&disk::prepare(&disk, mount_name.as_deref(), &bundle)?)?,
        Command::Resume { disk } => serde_json::to_string_pretty(&disk::resume(&disk)?)?,
        #[cfg(all(feature = "full", target_os = "linux"))]
        Command::Prune {
            disk,
            container,
            retain_from,
            renumber,
            expected_id,
            inspect,
        } => {
            if inspect {
                serde_json::to_string_pretty(&prune::inspect(&disk, &container)?)?
            } else {
                let expected = expected_id
                    .as_deref()
                    .map_or(prune::Expected::None, prune::Expected::Identity);
                serde_json::to_string_pretty(&prune::prune(
                    &disk,
                    &container,
                    retain_from,
                    renumber,
                    expected,
                )?)?
            }
        }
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
