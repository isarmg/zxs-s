# zxs-s 运维、命令行、构建与协议手册

本文档收录 zxs-s 的完整命令行用法、服务端离线维护流程、全平台源码离线构建、发行校验说明及 HTTP/1.1 通信契约。快速上手与磁盘布局概览请参见根目录 [README](../README.md)，底层事务恢复与架构约束详见 [系统设计规格书](../zxs-design-document.md)。

---

## 一、桌面客户端与工作区命令（`zxs-cli`）

### 1. 工作区与本机配置位置

- **工作区默认路径**：Windows 默认使用系统桌面下的 `zxs-s-workspace`；macOS 和 Linux 默认使用启动时的当前目录。
- **切换与搬移**：可在 `zxs-cli ui` 的「工作区 → 选择工作区」中选定任意已有目录并持久保存。命令行显式传入 `--workspace <目录>` 优先级最高；尚未保存工作区位置时可用环境变量 `ZXS_WORKSPACE` 指定默认值。搬移工作区时先关闭客户端与编辑器，用系统文件管理器移动含 `.zxs/` 在内的整个目录，再重新选择新位置。每次检出或提交成功后，工作区索引都会保存这一版的文件摘要。遇到索引损坏或格式无法读取时，可在新的空工作区检出，再从原目录核对、拷贝未提交的修改。
- **桌面本机配置目录**：Linux `~/.config/zxs/`（或 `$XDG_CONFIG_HOME/zxs`）· macOS `~/Library/Application Support/ZXS/` · Windows `%APPDATA%\ZXS\`（可用 `ZXS_CONFIG_DIR` 覆盖），存放 `profile.json` 与 `workspace-location.json`。服务器口令以明文保存于 `profile.json`；Linux 和 macOS 使用 `0600`，Windows 沿用用户配置目录权限。

文件名、目录名、盘名、ZIP 成员名及标签支持 ASCII 英文字母、数字、普通空格、`- _ . ( )`、基本汉字、平假名、片假名及 `々 ー ・`。例如 `資料 (1).txt`、`カレー.txt` 可用。每个文件名或目录段最长 255 个 UTF-8 字节，首尾空格、末尾句点、Windows 设备名和项目保留名 `.zxs` 会被拒绝。标签使用相同字符范围，保留原有空格。

名称按原始 UTF-8 字节精确匹配。在区分大小写的卷上，`Photo.jpg` 和 `photo.jpg` 是两个文件。导出到将两个名字视为同名的卷时，客户端报告冲突并保留已有内容。名称含非法字符时，服务端返回 HTTP `400` 和 `invalid_name`，可根据提示手动修改名称后重试。 [完整命名规则](../zxs-design-document.md#31-标识符命名空间与网络边界)

### 2. 常用子命令速查

| 命令 | 行为与关键选项 |
| --- | --- |
| `login [http://host:port]` / `logout` | 验证并保存服务器地址与口令（默认 `http://127.0.0.1:7738`，支持标准输入管道或 `ZXS_PASSWORD` 传口令）；`logout` 清除本机保存的登录凭据。 |
| `ui` | 在 `127.0.0.1` 随机端口启动本机管理网页并以一次性令牌打开默认浏览器，提供文件浏览、全库搜索、标签编辑、历史恢复、工作区提交与回收站管理。 |
| `ls [/盘/目录] [--q <词>] [--tag <标签>] [--cursor <游标>] [--limit <条数>]` | 指定目录时列出该目录下的文件与直接子目录；省略目录时跨全盘检索容器。 |
| `checkout <id> [--version <N>] [--to <本地路径>] [--backup]` | 检出容器到工作区。默认按服务端当前路径落盘，已自定义路径的追踪项沿用原本地路径。恢复旧版后按本地待提交修改保留，显式 `commit` 才发布新版；本地有未提交改动时加 `--backup` 先备份再恢复。 |
| `status` | 利用文件大小与纳秒级修改时间快速扫描工作区，输出新增项、修改项、缺失项、中断检出项及被忽略的非法 `.zxsignore` / 符号链接提示。 |
| `sync [--folder /盘/目录]` / `refresh` | `sync` 批量更新已追踪文件，加 `--folder` 递归检出并同步指定目录树（覆盖或跟随远端移动前强制核对本地 BLAKE3，保留本地修改）；`refresh` 在同步后输出最新工作区状态。存在失败项时均返回非零退出码。 |
| `commit <本地路径> [--folder /盘] [--name <名>] [--tag <签>]` | 提交新增文件或为已追踪文件追加新版本（核对服务端回执 BLAKE3）。首次提交默认沿用工作区内的相对父目录；直接放在工作区根目录的文件须用 `--folder /disk1` 指定目标数据盘。网页「提交当前目录」还会复核大小与修改时间未变的追踪项，确保等长覆盖编辑不漏提。 |
| `commit <路径> --on-conflict <策略>` | 遇到远端版本推进或追踪路径变更时默认暂停提示：可用 `append` 追加到远端当前位置最新版、`new --name <新文件名>` 另存为新容器，或 `pull` 自动备份本地改动后拉取远端最新版。 |
| `init-bundle [本地目录]` | 在已登记数据盘下将目录初始化为 ZIP 目录包：缺少 `.zip` 后缀时原地补齐并写入 `.zxsignore`（已有 `.zip`/`.ZIP` 保留原拼写），返回改名后的工作区相对路径。禁止在已有目录包内嵌套创建，忽略与独立追踪项重叠的手工 `.zxsignore`。 |
| `sync-delete <本地路径> [--expected-version <N>]` / `untrack <本地路径>` | `sync-delete` 带版本保护将本地已删追踪项对应的远端容器移入回收站；`untrack` 仅解除本机追踪记录（如远端已删时保留本地原文件）。 |
| `mkdir <目录>` / `mv-folder <原> <新>` / `rmdir <目录> [--recursive]` | 按路径逐级创建目录。同盘移动一次改名，跨盘移动由客户端逐个移动文件。普通 `rmdir` 删除空目录，加 `--recursive` 时先逐个回收文件，再删除空目录。 |
| `detail <id>` / `patch <id>` | `detail` 查看容器详情与历史版本；`patch` 用 `--folder`、`--name` 改路径，或用 `--tags`、`--clear-tags` 改标签。脚本可加 `--expected-path <完整原路径>`，将移动或改名限定在此前确认的位置。 |
| `recycle ls [--cursor <游标>] [--limit <条数>]` / `recycle move <id>` / `restore <回收ID> --folder <目录> [--name <名>]` / `recycle purge <回收ID \| --all>` | 查看在线回收盘记录、将容器移入回收站、还原到指定在线数据盘目录（分配新容器 ID，保留本地旧追踪项），或彻底清理单条/全部在线回收记录。 |

桌面客户端执行首次提交、另存新文件、移动或还原时，会先确认指定的目标父目录，按需在数据盘下逐级创建，再提交文件操作。「提交当前目录」在这一批中复用已确认的目录，按容器 ID 成批查询已追踪文件的远端摘要，并逐个提交。报告中的「已创建空文件夹」只计入选的本地空目录。若发布时目标目录已被移走或删除，客户端报告失败，保留本地文件供确认后重试。

跨盘移动目录和递归回收先列出文件及子目录。跨盘移动要求目标根目录尚未存在，先建立新目录（含空目录），再逐个移动文件。递归回收逐个核对原路径和版本后回收文件。最后从最深的源目录开始删除空目录。文件路径、版本或目标占用发生冲突时，客户端记录该项，继续处理其他文件，并跳过受阻的源目录及其祖先。服务器确认目录非空时，也保留该目录并继续处理其他分支。回执列出已经完成的项目和待处理问题，CLI 有未完成项时返回非零退出码。连接中断等结果未确认的失败会结束本批，回执保留此前已确认的结果。

发起跨盘目录移动的工作区根据每份成功回执更新对应追踪 ID，并尽量跟随干净的本地文件。本地修改保留，镜像处理冲突随回执另行报告。其他工作区可同步目标目录以检出新 ID 对应的文件。

清空回收站时，客户端先翻完在线回收盘的列表，收集本次要删除的回收 ID。桌面端显示待删项数量并要求确认，CLI 以 `recycle purge --all` 的显式选项确认。客户端逐条彻底删除，清单确定后新回收的文件保留。遇到已删除的条目会跳过，遇到其他失败会停止并报告已删除和剩余的数量。已经成功的删除无法撤销。

桌面网页确认跨盘目录移动、递归回收、单文件回收或裁剪后即可继续浏览，客户端在后台处理。单文件回收使用确认时的路径和版本。文件已移动或出现新版本时，服务端返回冲突，刷新后可以重新确认。

文件详情有两版或以上时，可在桌面网页选择「裁剪历史」，指定最早保留版本或保留最近几版。确认前会列出实际删除和保留的范围。服务端明确返回 `container_busy` 时，客户端在当前连接内按同一范围自动重试，并逐步拉开重试间隔。历史变化时需要重新确认范围。裁剪只删除服务器旧版本，本地文件和未提交修改不受影响。

---

## 二、服务端离线运维与存储恢复（`zxs`）

执行任何离线维护子命令前须先停止正在运行的 `zxs serve`。所有命令共用 `--data-dir`（或环境变量 `ZXS_DATA_DIR`、`ZXS_RECYCLE_DIR`）与全局排他文件锁 `<DATA_DIR>/.zxs/.lock`。

```sh
zxs --data-dir /srv/zxs sync-disks
zxs --data-dir /srv/zxs verify
zxs --data-dir /srv/zxs rebuild-index
printf '%s\n' '替换成你的新口令' | zxs --data-dir /srv/zxs reset-password
```

- **导入现有文件**：把待导入目录放入客户端工作区对应的数据盘目录，在客户端选择「提交当前目录」。服务端没有本机导入命令。
- **监听地址**：`zxs serve --listen <IP:端口>` 覆盖配置中的监听地址。
- **启动与接盘**。读取已登记盘的 `.zxs/disk.toml`。在线盘集合未变、索引完整且上次发布已结束时，直接使用索引。盘集合变化或索引丢失时重建。`sync-disks` 先确定包含已准备新盘的最终在线盘集合，再恢复或重建索引。索引处理成功后才保存新登记。停服期间手工更改过盘内文件，须先运行 `rebuild-index`。
- **移动与回收**。同盘改名保留容器 ID 和更新时间。单容器跨盘移动、回收和还原先回读校验目标，再发布并同步，随后移走源。还原和彻底删除均核对归档摘要及目录内容，发现分歧时保留归档并报错。跨盘目标和还原后的容器分配新 ID，回收项有独立 ID。若断电时源和目标都在正式目录，重启后两边都可查询，各自保留历史与标签。
- **异常恢复**。每次发布在更改正式目录前，将涉及的磁盘 ID 写入自己的 `<DATA_DIR>/.zxs/inflight/<tx_id>.dirty`。磁盘同步且索引提交后，这次发布清除自己的标记。启动时须接回所有待恢复标记列出的原盘。服务端按正式目录重建索引，对未参与事务的在线盘继续核对旧记录。追加版本已正式落盘但指针未更新时，服务端核对连续版本的元数据、大小和权限，再推进指针。重建期间移走已裁剪的旧版本，索引提交后清理暂存。发现标记异常、历史缺失、同版号元数据或归档摘要不符时，服务端保留现场并报错。全量正文哈希检查请用 `verify`。

### 从 v0.2.0 升级

1. 停止旧版服务并接回涉及未完成操作的磁盘。若服务端 `<DATA_DIR>/.zxs/inflight/` 中仍有待恢复事务，先用写入该记录的版本完成恢复并正常停服。用旧版 `zxs verify` 核对原件、历史及回收项，检查通过后继续升级。
2. 在服务停用期间，将服务端 `<DATA_DIR>/.zxs/index.sqlite` 移到备份位置。若仍有 `index.sqlite-wal` 或 `index.sqlite-shm`，也一并移到同一备份目录。保留磁盘上的原件及元数据、服务端配置和客户端工作区（含 `.zxs/workspace.sqlite`）。
3. 使用新版运行 `zxs --data-dir <DATA_DIR> rebuild-index` 和 `zxs --data-dir <DATA_DIR> verify`，均通过后启动新版服务并更新所有客户端。

---

## 三、从源码离线构建与发布

### 1. 构建基线与桌面/服务端编译

仓库通过 `rust-toolchain.toml` 锁定 **Rust 1.100.0**，服务端与客户端各自锁定离线 `vendor/`（`zxs-prepare` 复用客户端 `vendor/`），全程无需联网下载 crate。需要本机 C 编译器与链接器；服务端和桌面客户端的 `x86_64` 构建默认启用 `x86-64-v3`；磁盘准备工具不要求该基线。目标系统基线：服务端 Linux 6.6+（amd64 / arm64）；桌面端 Linux 6.6+、macOS 15+（Apple Silicon）、Windows 11 24H2+（MSVC）。

```sh
(cd zxs-server && cargo build --release --offline --locked)
(cd zxs-client && cargo build --release --offline --locked -p zxs-cli)
(cd tools/zxs-prepare && cargo build --release --offline --locked)
```

### 2. 依赖校验、测试与发行标签

- **依赖同步**：需 Python 3.11+。运行各自目录下的 `python3 tools/sync_vendor.py --check` 校验离线依赖和平台裁剪。裁剪按 Cargo 解析出的目标和功能进行：服务端只保留 Linux amd64 / arm64，客户端的清单也覆盖磁盘准备工具。锁文件中的非目标平台依赖仅保留离线解析和许可证所需的文件。升级依赖时先更新相关 `Cargo.lock`，再运行对应的 `tools/sync_vendor.py`。
- **测试执行**：根目录运行 `python3 tests/run.py`（支持 `--suite rust|integration|desktop|browser`），详见 [测试说明](../tests/README.md)。CI 对全部工程强制执行 `cargo clippy --all-targets --all-features -- -D clippy::pedantic -D warnings`。
- **发行标签**：标签须与对应 `Cargo.toml` 版本一致。`v*` 联合发布 3 个桌面客户端包、Linux x86_64 服务端包和单独的 Linux x86_64 磁盘准备工具包。`client-v*` 发布 3 个桌面客户端包。`prepare-v*` 发布三平台磁盘准备工具包。桌面客户端、服务端与准备工具的归档内含 `BUILD.txt`，记录版本、提交与编译器信息。发布页的 `SHA256SUMS` 可用于校对下载文件的 SHA-256。

---

## 四、HTTP/1.1 通信契约速查

以下契约对应当前源码。自建客户端须在上传、移动或还原前创建所需的父目录，并在追加版本时携带已确认的完整原路径。 [v0.2.0 手册](https://github.com/isarmg/zxs-s/blob/v0.2.0/docs/manual.md)

不同容器可同时收流和发布。同一容器、同一路径以及祖先与后代路径上的操作依次发布。服务端在取得相关资源后重新核对写入条件，例如两个客户端从同一版追加时，先成功的一方推进版号，另一方收到 `409`。已开始传输的下载可以沿用打开的句柄读完。客户端根据成功回执更新工作区。 [服务端操作流程图](server-flow.png)

服务端使用明文 HTTP，只部署在可信局域网内，或通过 VPN 访问。除 `POST /sessions` 外，所有请求均通过 `Authorization: Bearer <token>` 鉴权（禁止 URL 传参）。服务端仅在进程内存中保存令牌摘要；重启后客户端收到 `401` 会使用本机保存的口令自动重登续接，仅在执行 `reset-password` 或主动登出后需重新输入口令。

流式上传请求体为 `application/octet-stream`，必带 `Content-Length`（支持 `0` 字节空文件）与 `Zxs-Params`（无填充 Base64URL 编码的 UTF-8 JSON），可选附带 `Zxs-Blake3` 声明正文哈希，支持 `Expect: 100-continue` 预检。`Zxs-Params` 编码后最多 120 KiB，超过上限返回 `400 invalid_request`。请求头过大时，HTTP 层可在路由前直接返回 `431`。经反向代理部署时，上传能接受的参数还取决于代理对单个请求头和全部请求头的大小限制。桌面客户端发送完正文后，最多等 5 分钟接收发布回执的响应头。上传成功但响应丢失时，客户端重试核对远端最新 `latest_blake3`，内容一致直接认领。

容器列表和回收站列表的默认页长是 100 条。`limit=0` 返回 `400 invalid_request`，超过 256 时按 256 条返回。响应中的 `next_cursor` 非空时，将它作为下一次请求的 `cursor` 即可继续翻页。

| 方法与路径 | 请求参数与响应摘要 |
| --- | --- |
| `POST /sessions` | JSON `{"password":"…"}` → `201` 返回内存会话 `token`。 |
| `DELETE /sessions/current` | 销毁当前内存会话 → `204`。 |
| `POST /containers` | 上传首版。`Zxs-Params` 包含 `folder`、`name` 和可选的 `tags`。服务端在接收正文前和发布前都核对目标目录与名称。成功返回 `201` 和 `{container, version}`。 |
| `POST /containers/{id}/versions` | 追加新版。`Zxs-Params` 须带 `expected_version` 与 `expected_path`（已确认的完整原路径，含文件名）。任一字段缺失返回 `400`。路径或版本已变化返回 `409`。成功返回 `201` 和 `{container, version}`。 |
| `PATCH /containers/{id}` | 移动或改名时传 `folder`、`name` 中的一项或两项，并必填 `expected_path`（已确认的完整原路径，含文件名）。修改标签时同时传 `expected_tags`（编辑时看到的标签）和 `tags`（期望标签），空数组可用于清空。服务端按集合比较，标签已变返回 `409 tags_changed`。缺少相应前置条件或混用两类修改会返回 `400`。成功返回容器摘要，同盘保留原 ID，跨盘返回新 ID。 |
| `POST /containers/{id}/prune` | JSON 必填 `first_retained_version`、`expected_latest_version`、`expected_first_retained_version`，均为正整数。只删除首保留版之前的版本，必留最新版。同一容器有在途追加、跨盘移动或回收时立即返 `409`，当前历史与预期不符也返 `409`。请求边界无效返 `400`，容器不存在返 `404`。成功或最新版未变且已到同一边界返 `204`。 |
| `GET /containers` | 支持 `folder`、`recursive`、`tag`、`q`、`cursor`、`limit` 分页查询（含 `latest_blake3`）。也可单独传逗号分隔的 `ids` 查询最多 100 项，返回匹配的摘要，顺序未指定。普通最新版检出用 `?ids=<id>` 取得单个摘要，按 `latest_version` 下载并核对 `latest_blake3`。 |
| `GET /containers/{id}` | 返回 `container` 与升序排列的 `versions` 列表（含每版 `size` 与 `blake3`）。查看历史、指定版本检出和恢复中断检出使用此接口选取并核对版本。 |
| `GET` \| `HEAD /containers/{id}/versions/{version}/payload` | 校验原件路径末级为普通文件且长度与索引一致。`GET` 返回 `200` 和完整原件，`HEAD` 返回相同的响应头，正文为空。排队下载在取得传输名额后重新打开原件，版本已不可用时返回 `404`。两种方法都忽略 `Range` 和 `If-Range`。响应使用 `application/octet-stream`，并携带完整长度和强 BLAKE3 `ETag`。 |
| `DELETE /containers/{id}` | 将单个容器移入回收站。可传 `expected_version` 和 `expected_path`（完整原路径）作为查询参数。不匹配时返回 `409`。成功返回 `{recycle, recycle_disk, container}`。 |
| `GET /recycle` | 支持 `cursor`、`limit`，返回当前在线回收盘上的 `entries` 与 `next_cursor`。 |
| `POST /recycle/{id}/restore` | JSON 必填 `folder`、可选 `name` → 返回还原后的容器摘要，分配新容器 ID，保留历史与标签。 |
| `DELETE /recycle/{id}` | 彻底删除指定回收记录，成功返回 `{"purged":1}`。清空回收站由客户端先从 `GET /recycle` 收集回收 ID，再逐条调用此接口。 |
| `GET` \| `POST` \| `PATCH` \| `DELETE /folders` | `GET ?folder=<路径>[&recursive=true]` 列目录（`/` 列在线数据盘）。`POST {folder}` 在已有父目录中创建一级目录，新建返回 `201`，精确同名的目录已存在返回 `200`。`PATCH {from,to}` 同盘移动目录。`DELETE ?folder=<路径>` 删除空目录。 |

创建首版、移动文件或目录、还原回收项和新建目录，都要求目标的直接父目录已存在且拼写一致。自建客户端如需创建 `/disk1/资料/草稿`，先向 `POST /folders` 提交 `{"folder":"/disk1/资料"}`，收到 `200` 或 `201` 后再提交 `{"folder":"/disk1/资料/草稿"}`。每一级创建成功后会独立保留。父目录缺失返回 `404 not_found`，路径被其他对象占用或与实盘已有拼写冲突返回 `409`。首版发布时若目标目录已被移走或删除，先确认目标位置，再决定是否重新提交。目录按路径识别，发布前已在同一路径按相同拼写重建目录时，可向该目录发布。旧客户端若仍发送 `require_folder` 会收到 `400`，适配时应移除此字段。

直接访问启动时在线的磁盘时，如果该盘未通过身份检查，服务端返回 HTTP `503` 和 `disk_unavailable`。纯索引查询仍返回已提交的元数据。涉及挂载变更时须先停服。事务临时标记写满时返回 `507 storage_full`，释放空间后可以重试。若随后请求持续返回 `503 recovery_required`，请查看服务端首次记录的 `entering recovery mode` 日志，按事务 ID、失败阶段和原始错误定位原因。

照片、视频和音频请完整检出后，通过系统文件管理器或桌面端「打开」使用本地默认应用。HTTP 下载地址提供完整文件，适合先下载再播放。

**处理写入冲突**

例如，用户看到容器位于 `/disk1/资料/初稿.txt`，希望将其更名为 `定稿.txt`。自建客户端向 `PATCH /containers/{id}` 发送以下 JSON，`expected_path` 取自用户确认时看到的摘要。

```json
{"name":"定稿.txt","expected_path":"/disk1/资料/初稿.txt"}
```

命令行可执行 `zxs-cli patch <id> --name 定稿.txt --expected-path /disk1/资料/初稿.txt`。省略 `--expected-path` 时，CLI 在本次路径修改前按 ID 读取摘要，自动填入当时的完整原路径。桌面网页使用打开编辑对话框时所选行的路径。如果其他客户端随后移动了文件，刷新列表并核对新位置后再提交。

标签更新的 JSON 请求体上限为 2 MiB，可同时容纳原集合和期望集合。每份落盘的容器元数据上限为 1 MiB。桌面网页从打开标签编辑器时的集合计算改动，CLI 从本次命令读到的集合计算改动。例如两台机器分别新增「财务」和「归档」，客户端自动合并后会保留两个标签。

HTTP `409` 的 JSON 响应包含 `code` 与 `message`，部分冲突另含 `reason`。客户端可以按下表处理。缺少 `reason` 或遇到未知值时，按通用冲突显示 `message`。

| `reason` | 客户端处理 |
| --- | --- |
| `path_changed` | 重新读取容器位置并请用户确认新位置，再决定是否提交修改。 |
| `version_changed` | 重新读取最新版号或历史范围，让用户核对追加、回收或裁剪的依据。 |
| `tags_changed` | 读取最新标签，保留另一端的改动，重新应用本次增加和移除的标签。客户端自动重试一次，再次冲突时提示用户核对。 |
| `container_busy` | 裁剪尚未开始。可以在写入结束后按原确认范围重试，服务端会重新核对历史。 |
| `target_occupied` | 刷新目标目录，提示另选位置或名称。 |
| `folder_not_empty` | 刷新目录内容。用户确认后，可列出子树并逐个回收容器，再删除空目录。 |
