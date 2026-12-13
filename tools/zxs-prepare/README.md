# zxs-s 磁盘准备工具

`zxs-prepare` 是独立的桌面命令行程序，包含 Linux、macOS 和 Windows 共用的本机浏览器界面。工具直接写入 zxs-s 磁盘格式。构建使用 Rust 1.100.0 和仓库已有的第三方离线源码。

## 构建和启动

工具使用 BLAKE3 的平台实现。x86_64 按运行时 CPU 能力选择 SIMD 实现，Apple Silicon 使用 NEON。

同一个 `v1.0.5` 发行版提供三平台的 `zxs-prepare` 免安装包。解压后可单独运行，无参数时会打开默认浏览器中的本机界面。 [发行页](https://github.com/isarmg/zxs-s/releases/tag/v1.0.5) · [SHA-256 校验清单](https://github.com/isarmg/zxs-s/releases/download/v1.0.5/SHA256SUMS)

- Windows x64 双击 `zxs-prepare.exe`。用完可关闭工具打开的命令窗口。 [下载 ZIP](https://github.com/isarmg/zxs-s/releases/download/v1.0.5/zxs-prepare-1.0.5-x86_64-pc-windows-msvc.zip)
- macOS ARM64 在解压目录执行 `./zxs-prepare`。 [下载 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.5/zxs-prepare-1.0.5-aarch64-apple-darwin.tar.gz)
- Linux x86_64 在解压目录执行 `chmod +x zxs-prepare`，再执行 `./zxs-prepare`。 [下载 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.5/zxs-prepare-1.0.5-x86_64-unknown-linux-gnu.tar.gz)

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

## 准备空盘

选择位于已准备磁盘之外的空目录作为新盘根。网页可以选择数据盘或回收盘用途。CLI 使用 `init`。

```sh
zxs-prepare init /mnt/disk1 --kind data
zxs-prepare init /mnt/rec1 --kind recycle
```

工具在所选目录的 `.zxs/disk.toml` 写入盘用途和盘身份。

### Linux 专用子目录

ext4 磁盘的挂载根有 `lost+found` 时，可在盘内为 zxs-s 创建专用子目录。先确认物理数据盘和回收盘已分别挂载到 `/mnt/disk1` 和 `/mnt/rec1`。在服务停止时，选定一个固定的工作目录，从该目录执行本节命令。示例由当前用户运行准备工具和服务端。

```sh
sudo install -d -o "$(id -u)" -g "$(id -g)" /mnt/disk1/zxs /mnt/rec1/zxs
mkdir -p ./zxs-data/disk1 ./zxs-data/rec1
```

创建绑定目标后，确认 `./zxs-data/disk1` 和 `./zxs-data/rec1` 均为空目录，再执行 `mount --bind`。

```sh
sudo mount --bind /mnt/disk1/zxs ./zxs-data/disk1
sudo mount --bind /mnt/rec1/zxs ./zxs-data/rec1
```

空盘绑定完成后，把快速开始中的库根换成 `./zxs-data`，从同一工作目录执行其中的初始化和启动命令。重启后先恢复物理盘和对应的绑定挂载，再启动服务。若先准备已有数据的子目录再绑定，使用 `zxs-prepare prepare /mnt/disk1/zxs --mount-name disk1` 按最终目录名校验路径长度。 [快速开始](https://github.com/isarmg/zxs-s#快速开始)

## 准备已有数据的盘

选择尚未准备的盘目录，准备期间停止其他程序向该目录写入。网页可逐层浏览，在「处理方式」列选择 ZIP。无法单独打包的项目会在该列显示原因。开始准备前，确认框会列出目标盘路径、服务端挂载名和所选 ZIP 数量。CLI 用 `scan` 列出盘根，用 `--within` 浏览子目录，用可重复的 `--bundle` 指定扫描结果中的原始路径。生成的容器和目录使用源名称的准确拼写。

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

由管理员在同一库根下创建各盘的一级挂载目录，完成挂载并确认服务账号可写，再用该账号准备磁盘并在 Linux 上运行 `init-library`。数据盘和回收盘各需至少一块。 [升级已有库](https://github.com/isarmg/zxs-s/blob/v1.0.5/docs/manual.md#升级到-v105)

```sh
printf '%s\n' '<初始口令>' | zxs-prepare init-library --data-dir /srv/zxs/data
zxs --data-dir /srv/zxs/data serve
```

初始化从环境变量 `ZXS_PASSWORD` 读取密码，也可以通过管道提供一行密码。默认监听 `0.0.0.0:7738`。服务端每次启动都扫描库根的一级子目录，按 `.zxs/disk.toml` 的 `kind` 区分在线数据盘和回收盘，在内存中索引正式目录和版本。

增减磁盘时先停服，完成挂载变更后重启。准备工具在临时记录中保存输出树的 BLAKE3 摘要，包含空目录、容器路径和两层元数据。尚未写入盘身份时，`resume` 在继续移动任何项目之前，核对盘根、备份及暂存的顶层项目，递归检查暂存和已就位的全部输出，重算容器数、原件长度与 BLAKE3。核对失败时保留现场；修复后可再次运行 `resume`。全部结果就位、暂存清空后才写入 `.zxs/disk.toml`，服务端启动时即可发现此盘。Linux 和 macOS 会同时同步文件与目录项。Windows 同步文件，断电后目录项的持久性取决于目标卷。

v1.0.4 留下的未发布准备记录没有完整清单，当前工具会停止。先核对原件、`.zxs/originals/`、`.zxs/prepare/tree/` 和已移到盘根的输出。只有确认完整后才可使用原版本完成准备；无法确认时请从完整备份恢复原件，重新准备。若盘身份已经发布且与记录完全一致，`resume` 只清理剩余准备记录和空暂存目录，不会还原或重新检查服务端已经使用的内容。

如果已经准备好磁盘但准备记录的最后一次目录同步失败，工具会报告这个阶段。用 `scan <盘根>` 核对实际状态。

准备工具按目标文件系统的默认权限创建原件。服务端扫描和离线裁剪按原件类型、长度和版本元数据检查盘上内容。

停服后可用 `zxs --data-dir <库根> verify` 查看本次发现的磁盘，并核对原件长度与 BLAKE3。

## 离线裁剪历史版本

完整版在 Linux、macOS 和 Windows 上均支持离线查看历史、裁剪和重新编号。用 `zxs-prepare prune` 传入已准备的数据盘根和盘内容器的相对路径。磁盘可单独挂载到另一台机器，使用系统可读写的文件系统。数据盘仍由服务端使用时先停服，工具锁定盘上的 `.zxs/disk.toml`。本机浏览器界面可展开「离线裁剪历史版本」，先读取盘上历史，再确认裁剪或重新编号。

```sh
zxs-prepare prune /mnt/disk1 文档/文件.txt --inspect
zxs-prepare prune /mnt/disk1 文档/文件.txt --retain-from 4
zxs-prepare prune /mnt/disk1 文档/文件.txt --renumber
zxs-prepare prune /mnt/disk1 文档/文件.txt \
  --retain-from 4 --renumber --expected-id "$old_id"
```

macOS 可将示例中的盘根换成 `/Volumes/disk1`。Windows PowerShell 可执行 `.\zxs-prepare.exe prune 'D:\zxs-s' '文档/文件.txt' --inspect`，盘内相对路径也可用 `\` 分隔。

`--retain-from 4` 永久移除编号小于 4 的版本。`v4` 必须实际存在，保留版沿用原编号。`--renumber` 将保留的版本按原顺序从 `v1` 连续编号。编号发生变化时，容器获得新的 ID，保留原件和其他元数据。已有客户端工作区可按新 ID 重新建立追踪。裁剪和重新编号一起执行时，将 `--inspect` 返回的旧 ID 传给 `--expected-id`，使旧命令在容器 ID 更换后再次运行时被拒绝。

删除或重新编号之前会逐个读取保留版，核对 BLAKE3。校验失败时原版本全部保留，`--inspect` 仍可读取版本清单。

重新编号先发布新容器 ID，再按原编号升序移动版本目录。各版的 `.zxs` 和原件随目录一起移动，版本号由目录名决定。命令报错时，先用 `--inspect` 核对当前容器 ID 和现存版本。若有已移出的版本留在暂存，错误会给出其所在路径。

## 验证

```sh
cargo test --offline --locked
cargo clippy --offline --locked --all-targets --all-features -- -D clippy::pedantic -D warnings
```
