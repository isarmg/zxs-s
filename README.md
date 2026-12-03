# zxs-s 单盘版

本分支把一个 Linux 文件系统作为整个文件库。客户端看到的 `/` 就是 `--data-dir` 指定的目录。根目录可以直接存文件，也可以新建、移动和删除普通目录。每个版本的原件都可以从磁盘上独立读取。

## 从源码运行

使用本分支的服务端和客户端。GitHub 上的 `v0.4.0` 安装包对应多盘主线。

```sh
git clone --branch single-disk https://github.com/isarmg/zxs-s.git
cd zxs-s
(cd zxs-server && cargo build --offline --locked --release)
(cd zxs-client && cargo build --offline --locked --release)
```

将 `/srv/zxs/library` 换成所选磁盘上的专用目录，输入口令后启动服务。

```sh
read -rs -p '库口令 ' password && printf '\n'
printf '%s\n' "$password" | zxs-server/target/release/zxs init --data-dir /srv/zxs/library
unset password
zxs-server/target/release/zxs serve --data-dir /srv/zxs/library
```

已有普通文件时，先在所选目录运行 `zxs-prepare prepare <目录>`，再对同一目录执行 `zxs init`。转换工具会在 `.zxs/originals/` 保留原件。

客户端运行 `zxs-cli ui` 打开本机界面，或用 `zxs-cli login http://<服务器地址>:7738` 登录。服务使用明文 HTTP，部署在可信局域网或 VPN 内。

## 磁盘布局

```text
library/
├── .zxs/
│   ├── config.toml、.lock
│   ├── inflight/                     每个发布中的事务有自己的标记
│   ├── staging/                     上传暂存及待清理的退役文件
│   └── recycle/<Unix秒>_<回收ID>/
│       └── 原文件名/                  被整体移入回收站的容器
└── 文档/方案.docx/
    ├── .zxs                          容器 ID、标签、创建时间和元数据更新时间
    └── v000001/
        ├── .zxs                      版本元数据与 BLAKE3
        └── 方案.docx                 只读原件
```

版本范围由连续的正式版本目录决定。例如只有 `v000003` 和 `v000004` 时，最早保留第 3 版，最新版为第 4 版。文件、版本、回收站和暂存共用同一文件系统。每次启动都扫描整个库并建立内存 SQLite 索引，索引随服务进程退出释放。回收和还原通过同盘重命名移动整个容器，保留容器 ID 和原件。全量内容校验使用 `zxs verify`。回收站与原件共用同一块盘，盘损坏时两者会同时受影响。

## ZIP 工作区

将代码库、笔记库或工程目录作为单个容器管理，避免为大量碎文件逐一建容器：

- **桌面端**：在工作区子目录创建 `.zxsignore`（或执行 `zxs-cli init-bundle`），目录以 `.zip` 后缀文件夹形态直接在本地编辑；提交时自动过滤忽略项并整包上传，检出与同步时保留本地忽略文件不变。
- **服务端**：仅作为单个标准 `.zip` 原件存储与校验，不解析包内结构，裸盘可直接解压。

## 文档索引

| 文档 | 内容 |
| --- | --- |
| [服务端操作流程图][server-flow] | 从客户端请求到服务端校验、磁盘发布和回执的流程 |
| [docs/manual.md][manual] | CLI 完整命令、本机配置路径、服务端离线运维、源码构建、发行校验与 HTTP 接口表 |
| [tools/zxs-prepare/README.md][prepare] | 存量原件转换与单盘文件库接入 |
| [zxs-design-document.md][design] | 架构边界、单盘事务恢复、冲突处理与设计指标 |
| [tests/README.md][tests] | 单元、集成、桌面与浏览器测试说明 |

[server-flow]: docs/server-flow.png
[manual]: docs/manual.md
[prepare]: https://github.com/isarmg/zxs-s/blob/single-disk/tools/zxs-prepare/README.md
[design]: zxs-design-document.md
[tests]: https://github.com/isarmg/zxs-s/blob/single-disk/tests/README.md
