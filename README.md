# zxs-s

面向高速局域网与多物理盘的文件与线性版本管理系统。服务端在磁盘上直接保存真实目录与版本原件，桌面端映射本机目录供任意软件编辑。

[下载](#下载) · [快速开始](#快速开始) · [文件结构](#文件结构) · [ZIP 工作区](#zip-工作区) · [使用与协议手册][manual] · [设计规格书][design] · [MIT](LICENSE)

## 特点

- **裸盘直读**：不设私有对象池，不以哈希或 UUID 命名目录。版本以原件形式保存，拔下硬盘即可在其他电脑直接读取。
- **显式版本**：桌面端日常保存只写本地，显式提交才生成新版本；传输、迁移与覆盖前全程校验 BLAKE3。
- **目录整包**：含 `.zxsignore` 的目录在本地直接作为普通文件夹编辑，提交时打包为标准 `.zip` 单容器收发。
- **轻量原生**：服务端与桌面端各为单一可执行文件，桌面客户端内置本机网页界面。服务端使用明文 HTTP，只部署在可信局域网内，或通过 VPN 访问。

## 下载

| 平台 | 桌面客户端 `zxs-cli` | 磁盘准备工具 `zxs-prepare` | 服务端 `zxs` |
| --- | --- | --- | --- |
| Windows 11 x64 | [MSI 安装包](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-s-Windows-x64.msi) | [ZIP 免安装包](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-prepare-1.0.3-x86_64-pc-windows-msvc.zip) | — |
| macOS 15+ ARM64 | [客户端 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-cli-1.0.3-aarch64-apple-darwin.tar.gz) | [准备工具 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-prepare-1.0.3-aarch64-apple-darwin.tar.gz) | — |
| Linux 6.6+ x86_64 | [客户端 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-cli-1.0.3-x86_64-unknown-linux-gnu.tar.gz) | [准备工具 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-prepare-1.0.3-x86_64-unknown-linux-gnu.tar.gz) | [服务端 tar.gz](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/zxs-server-1.0.3-x86_64-unknown-linux-gnu.tar.gz) |

服务端、桌面客户端与磁盘准备工具的版本均为 **1.0.3**。七个文件均可用发布页的 SHA-256 清单校验。v1.0.3 的建库和离线裁剪使用 Linux 版准备工具。 [v1.0.3 发布页](https://github.com/isarmg/zxs-s/releases/tag/v1.0.3) · [SHA256SUMS](https://github.com/isarmg/zxs-s/releases/download/v1.0.3/SHA256SUMS)

## 快速开始

以下服务端命令适用于 `main` 分支的共用库根。使用下载页的 v1.0.3 时，请按该版本的建库步骤配置。 [v1.0.3 快速开始](https://github.com/isarmg/zxs-s/blob/v1.0.3/README.md#快速开始)

服务端示例使用程序名。请先将解压后的程序目录加入 `PATH`，或直接指定可执行文件的路径。

1. **启动服务端**。正式部署时，由管理员在同一库根下为每块数据盘和回收盘创建不同的一级挂载目录。先完成挂载并确认服务账号可写，再用该账号准备磁盘、建库和启动服务。若新 ext4 盘根含 `lost+found`，可用盘内专用目录做绑定挂载。[Linux 专用子目录][bind-mount] · [存量盘转换][prepare]

本机试用可在当前用户可写的临时目录创建库。下列命令将服务绑定到本机回环地址。

```sh
library=$(mktemp -d)
mkdir "$library/disk1" "$library/rec1"
zxs-prepare init "$library/disk1" --kind data
zxs-prepare init "$library/rec1" --kind recycle
printf '%s\n' '<口令>' | zxs-prepare init-library --data-dir "$library"
zxs serve --data-dir "$library" --listen 127.0.0.1:7738
```

2. **连接客户端**：Windows 安装 MSI 后，在开始菜单搜索并打开 `zxs-s`，也可在安装目录执行 `.\zxs-cli.exe ui`。macOS 和 Linux 在解压目录执行 `./zxs-cli ui`；若已加入 `PATH`，可用 `zxs-cli ui`。
   浏览器未自动打开时，把终端显示的完整地址复制到本机浏览器。命令行参数见 [使用手册][manual]。

## 文件结构

系统元数据统一收敛在唯一保留名 `.zxs` 下，不占用业务文件名。

### 服务端磁盘

`--data-dir` 指向库根。每块磁盘使用不同的一级目录名，服务端按 `.zxs/disk.toml` 中的 `kind` 区分数据盘和回收盘。

```text
<库根>/
├── .zxs/                            # 全局配置与进程排他锁
├── disk1/                           # 物理数据盘（客户端显示为 /disk1）
│   ├── .zxs/                        # 盘身份标记与本盘暂存区
│   └── 文档/方案.docx/              # 容器目录名 = 真实文件名
│       ├── .zxs                     # 容器元数据（ID、标签、时间）
│       ├── v000001/
│       │   ├── .zxs                 # 版本元数据（提交时间、原件名、大小、BLAKE3）
│       │   └── 方案.docx            # 原件
│       └── v000002/
│           ├── .zxs
│           └── 方案.docx
└── rec1/                            # 物理回收盘（多盘按剩余空间自动分配）
    ├── .zxs/                        # 盘身份标记与本盘暂存区
    └── <Unix秒>_<回收ID>/            # 批次清单与含全部版本的原容器
```

每块盘使用自己的 `.zxs/staging/` 保存待发布或已退役的数据。版本号取自 `v000001` 等目录名，最大编号为最新版。启动时扫描库根的一级子目录并发现在线盘。同步在线盘的文件系统后扫描正式目录建立内存 SQLite 索引，再清理暂存。增减磁盘时先停服，完成挂载变更后重启。已有双根库的调整步骤见[使用手册][manual]。

### 客户端工作区

桌面工作区按 `<数据盘>/<目录>` 镜像本地可编辑文件。

```text
<桌面工作区>/
├── .zxs/                            # 本地追踪库 workspace.sqlite 与覆盖前自动备份
└── disk1/
    ├── 文档/方案.docx               # 普通文件：本地直接修改，显式提交后升版
    └── 工程/源码.zip/               # ZIP 工作区：本地以普通文件夹形态读写
        ├── .zxsignore               # 目录包标记与忽略规则
        ├── src/                     # 纳入版本打包的目录与文件
        └── target/                  # 被规则忽略、仅保留在本机的目录
```

## ZIP 工作区

将代码库、笔记库或工程目录作为单个容器管理，避免为大量碎文件逐一建容器：

- **桌面端**：在工作区子目录创建 `.zxsignore`（或执行 `zxs-cli init-bundle`），目录以 `.zip` 后缀文件夹形态直接在本地编辑；提交时自动过滤忽略项并整包上传，检出与同步时保留本地忽略文件不变。
- **服务端**：仅作为单个标准 `.zip` 原件存储与校验，不解析包内结构，裸盘可直接解压。

## 文档索引

| 文档 | 内容 |
| --- | --- |
| [服务端操作流程图][server-flow] | 从客户端请求到服务端校验、磁盘发布和回执的流程 |
| [docs/manual.md][manual] | CLI 完整命令、本机配置路径、服务端离线运维、源码构建、发行校验与 HTTP 接口表 |
| [tools/zxs-prepare/README.md][prepare] | 空盘初始化、数据盘转换、Linux 建库，以及 Linux、macOS 和 Windows 上的离线历史检查、裁剪及重新编号 |
| [zxs-design-document.md][design] | 架构边界、多盘事务恢复、冲突处理与设计指标 |
| [tests/README.md][tests] | 单元、集成、桌面与浏览器测试说明 |

[server-flow]: https://github.com/isarmg/zxs-s/blob/main/docs/server-flow.png
[manual]: https://github.com/isarmg/zxs-s/blob/main/docs/manual.md
[prepare]: https://github.com/isarmg/zxs-s/blob/main/tools/zxs-prepare/README.md
[bind-mount]: https://github.com/isarmg/zxs-s/blob/main/tools/zxs-prepare/README.md#linux-专用子目录
[design]: https://github.com/isarmg/zxs-s/blob/main/zxs-design-document.md
[tests]: https://github.com/isarmg/zxs-s/blob/main/tests/README.md
