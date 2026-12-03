# zxs-s 磁盘准备工具

`zxs-prepare` 是独立的桌面命令行程序，包含 Linux、macOS 和 Windows 共用的本机浏览器界面。工具直接写入 zxs-s 磁盘格式。构建使用 Rust 1.100.0 和仓库已有的第三方离线源码。

## 构建和启动

工具使用 BLAKE3 的平台实现。x86_64 按运行时 CPU 能力选择 SIMD 实现，Apple Silicon 使用 NEON。

从 `prepare-v` 版本下载对应平台的免安装包。`v` 联合版本也提供独立的 Linux x86_64 工具包。解压后的程序可单独运行，无参数时会打开默认浏览器中的本机界面。 [下载发布包](https://github.com/isarmg/zxs-s/releases)

- Windows x64 双击 `zxs-prepare.exe`。用完可关闭工具打开的命令窗口。
- Linux x86_64 在解压目录执行 `chmod +x zxs-prepare`，再执行 `./zxs-prepare`。
- macOS ARM64 在解压目录执行 `./zxs-prepare`。

浏览器未自动打开时，可手动打开终端显示的本机地址。在终端中按 `Ctrl+C` 可结束工具。显式调用 `ui` 的启动方式和 `scan`、`init`、`prepare`、`resume` 命令同样可用。

在解压目录运行下文命令时，Linux 和 macOS 用 `./zxs-prepare`，Windows PowerShell 用 `.\zxs-prepare.exe`。已将程序所在目录加入 `PATH` 时，可直接使用 `zxs-prepare`。

从源码构建时运行以下命令。

```sh
cd tools/zxs-prepare
cargo build --offline --locked --release
./target/release/zxs-prepare
```

在专用设备上可用 `cargo build --offline --locked --release --no-default-features` 构建仅含 `scan`、`init` 和 `resume` 的版本。

Windows 可双击 `target\release\zxs-prepare.exe`。浏览器打开后输入所选磁盘的挂载目录，例如 `/mnt/disk1`、`/Volumes/disk1` 或 `D:\zxs-s`。挂载目录的完整路径（含父目录）须使用 UTF-8。

## 空库初始化

单盘服务直接用 `zxs --data-dir /mnt/disk1/library init` 创建空库。先挂载文件系统，再为文件库指定专用目录，例如 ext4 上的 `/mnt/disk1/library`。库根和原件、暂存、回收目录共用该文件系统。下文的转换工具用于把普通文件接入新库。

## 准备已有数据的盘

选择尚未登记的盘目录，准备期间停止其他程序向该目录写入。网页可逐层浏览，在「处理方式」列选择 ZIP。无法单独打包的项目会在该列显示原因。开始准备前，确认框会列出目标盘路径、服务端挂载名和所选 ZIP 数量。CLI 用 `scan` 列出盘根，用 `--within` 浏览子目录，用可重复的 `--bundle` 指定扫描结果中的原始路径。生成的容器和目录使用源名称的准确拼写。

导入结果的文件名、目录名、挂载名和 ZIP 成员名须符合项目的受限 UTF-8 字符白名单。准备前可在原盘改好白名单外的名称，也可在目录包的 `.zxsignore` 中排除相应成员。 [命名规则](https://github.com/isarmg/zxs-s/blob/main/zxs-design-document.md#31-标识符命名空间与网络边界)

`prepare` 要求目录中有待准备的内容。原挂载目录为空时先检查磁盘是否挂载；确认新盘为空时用 `init`。

```sh
zxs-prepare scan /mnt/disk1
zxs-prepare scan /mnt/disk1 --within '文档'
zxs-prepare prepare /mnt/disk1 --bundle '照片/旅行' --bundle '文档/手册.pdf'
```

- 完整逻辑路径包含服务端挂载名和转换后的最终名称，上限为 1,024 个 UTF-8 字节。默认使用所选目录名作为挂载名。两者不同时，请在网页填写「服务端挂载名」，或在 `prepare` 加 `--mount-name <名称>`。
- 默认保留目录层级、空目录和文件名。每个普通文件生成独立容器，原件放入 `v000001/`。已有 ZIP 可直接作为单文件容器保留。
- 选择 **ZIP 目录包** 会把该文件或目录打成一个容器。目录名已有 `.zip` 后缀时沿用原名。只读取名称精确为 `.zxsignore` 的根目录清单。包内首项为 `.zxsignore`，没有清单时使用空规则。
- 工具先生成并同步盘内暂存，随后把原件移到 `.zxs/originals/` 并发布容器。准备需要足够空间同时存放原数据和转换结果。出现名称冲突或不支持的文件类型时原数据留在原处。
- 切换已开始时可以在网页选择「继续准备」，或运行 `zxs-prepare resume /mnt/disk1`。原件和准备结果都在所选磁盘上。

## 接入服务端

转换完成后，以所选目录为库根运行 `zxs --data-dir /mnt/disk1/library init`，然后启动 `zxs --data-dir /mnt/disk1/library serve`。客户端的 `/` 对应该目录本身。服务端在初始化时检查准备任务是否仍在进行，以及正式文件树的结构。转换器生成的原件备份仍在 `.zxs/originals` 下。

Linux 服务端使用支持 POSIX 权限的文件系统。Linux 和 macOS 上工具将原件设为 `0444`，Windows 上则设置只读属性。若迁入 Linux 文件系统时未保留 `0444`，在初始化库前对该准备目录补齐原件模式。以下命令以 `/mnt/disk1` 为准备目录。采用本页的绑定示例时，用 `./zxs-data/disk1`。命令跳过盘根的系统目录和全部 `.zxs` 元数据文件。

```sh
find /mnt/disk1 -type d -name .zxs -prune -o -type f ! -name .zxs -exec chmod 0444 -- {} +
```

初始化后可用 `zxs --data-dir <数据根> verify` 核对原件长度与 BLAKE3。

## 验证

```sh
cargo test --offline --locked
cargo clippy --offline --locked --all-targets --all-features -- -D clippy::pedantic -D warnings
```
