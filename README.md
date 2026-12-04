# zxs-s

面向高速局域网与多物理盘的文件与线性版本管理系统。服务端在磁盘上直接保存真实目录与只读原件，桌面端映射本机目录供任意软件编辑。

[下载](#下载) · [快速开始](#快速开始) · [文件结构](#文件结构) · [ZIP 工作区](#zip-工作区) · [使用与协议手册][manual] · [设计规格书][design] · [MIT](LICENSE)

## 特点

- **裸盘直读**：不设私有对象池，不以哈希或 UUID 命名目录；每个历史版本均为 `0444` 只读原件，拔下硬盘即可在其他电脑直接读取。
- **显式版本**：桌面端日常保存只写本地，显式提交才生成新版本；传输、迁移与覆盖前全程校验 BLAKE3。
- **目录整包**：含 `.zxsignore` 的目录在本地直接作为普通文件夹编辑，提交时打包为标准 `.zip` 单容器收发。
- **轻量原生**：服务端与桌面端各为单一可执行文件，桌面客户端内置本机网页界面。服务端使用明文 HTTP，只部署在可信局域网内，或通过 VPN 访问。

## 下载

| 平台 | 说明 | 直达链接 |
| --- | --- | --- |
| Windows 11 x64 | 桌面客户端安装包（含 `zxs-cli` 与网页界面） | [下载 MSI](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/zxs-s-Windows-x64.msi) |
| macOS 15+ (ARM64) | 桌面客户端（`zxs-cli` 与网页界面） | [zxs-cli-0.5.0-aarch64-apple-darwin.tar.gz](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/zxs-cli-0.5.0-aarch64-apple-darwin.tar.gz) |
| Linux x86_64（桌面） | 桌面客户端（Linux 6.6+） | [zxs-cli-0.5.0-x86_64-unknown-linux-gnu.tar.gz](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/zxs-cli-0.5.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux x86_64（服务端） | 存储服务 `zxs` | [zxs-server-0.5.0-x86_64-unknown-linux-gnu.tar.gz](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/zxs-server-0.5.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux x86_64（磁盘准备） | 磁盘准备工具 `zxs-prepare` | [zxs-prepare-0.1.10-x86_64-unknown-linux-gnu.tar.gz](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/zxs-prepare-0.1.10-x86_64-unknown-linux-gnu.tar.gz) |

上表五个文件均可用发布页的 SHA-256 清单校验。Windows 和 macOS 用户也可从 `v0.5.0` 源码构建磁盘准备工具 0.1.10。 [所有版本](https://github.com/isarmg/zxs-s/releases) · [v0.5.0 校验清单](https://github.com/isarmg/zxs-s/releases/download/v0.5.0/SHA256SUMS) · [准备工具构建说明](https://github.com/isarmg/zxs-s/blob/v0.5.0/tools/zxs-prepare/README.md#构建和启动)

**从 v0.4.0 升级需要另建库。** 请保留旧库及工作区，以便查阅原有历史、标签和回收项。在新库导入所需文件后，用 v0.5.0 客户端建立新工作区。 [v0.5.0 升级步骤](https://github.com/isarmg/zxs-s/blob/v0.5.0/docs/manual.md#从-v040-升级到-v050)

## 快速开始

服务端示例使用程序名。请先将解压后的程序目录加入 `PATH`，或直接指定可执行文件的路径。

1. **启动服务端**：先将数据盘与回收盘挂载到示例中的目录。本机试用可用 `mkdir -p /srv/zxs/data/disk1 /srv/zxs/recycle/rec1` 创建两个空目录。随后准备空盘、登记口令并启动服务（默认监听 `0.0.0.0:7738`，存量盘转换见 [磁盘准备说明][prepare]）。

```sh
zxs-prepare init /srv/zxs/data/disk1 --kind data
zxs-prepare init /srv/zxs/recycle/rec1 --kind recycle
printf '%s\n' '<口令>' | zxs-prepare init-library --data-dir /srv/zxs/data --recycle-dir /srv/zxs/recycle
zxs serve --data-dir /srv/zxs/data
```

2. **连接客户端**：Windows 安装 MSI 后，在开始菜单搜索并打开 `zxs-s`，也可在安装目录执行 `.\zxs-cli.exe ui`。macOS 和 Linux 在解压目录执行 `./zxs-cli ui`；若已加入 `PATH`，可用 `zxs-cli ui`。
   浏览器未自动打开时，把终端显示的完整地址复制到本机浏览器。命令行参数见 [使用手册][manual]。

## 文件结构

系统元数据统一收敛在唯一保留名 `.zxs` 下，不占用业务文件名。

### 服务端磁盘

数据根与回收根下的一级子目录分别对应各块独立磁盘：

```text
<数据根>/
├── .zxs/                            # 全局配置与进程排他锁
└── disk1/                           # 物理数据盘（客户端显示为 /disk1）
    ├── .zxs/                        # 盘身份标记与本盘暂存区
    └── 文档/方案.docx/              # 容器目录名 = 真实文件名
        ├── .zxs                     # 容器元数据（ID、标签、时间）
        ├── v000001/
        │   ├── .zxs                 # 版本元数据（时间、大小、BLAKE3）
        │   └── 方案.docx            # 0444 只读原件
        └── v000002/
            ├── .zxs
            └── 方案.docx

<回收根>/
└── rec1/                            # 物理回收盘（多盘按剩余空间自动分配）
    ├── .zxs/                        # 盘身份标记与本盘暂存区
    └── <Unix秒>_<回收ID>/            # 批次清单与含全部版本的原容器
```

每块盘使用自己的 `.zxs/staging/` 保存待发布或已退役的数据。版本按实际存在的有效目录编号升序排列，最大编号为最新版。服务启动时同步所有在线盘的文件系统，扫描正式目录建立内存 SQLite 索引，再清理在线盘的暂存。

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
| [tools/zxs-prepare/README.md][prepare] | 空盘初始化、数据盘转换、建库与离线裁剪 |
| [zxs-design-document.md][design] | 架构边界、多盘事务恢复、冲突处理与设计指标 |
| [tests/README.md][tests] | 单元、集成、桌面与浏览器测试说明 |

[server-flow]: https://github.com/isarmg/zxs-s/blob/main/docs/server-flow.png
[manual]: https://github.com/isarmg/zxs-s/blob/main/docs/manual.md
[prepare]: https://github.com/isarmg/zxs-s/blob/main/tools/zxs-prepare/README.md
[design]: https://github.com/isarmg/zxs-s/blob/main/zxs-design-document.md
[tests]: https://github.com/isarmg/zxs-s/blob/main/tests/README.md
