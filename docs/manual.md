# zxs-s 运维、命令行、构建与协议手册

本文档收录 zxs-s 的完整命令行用法、服务端离线维护流程、全平台源码离线构建、发行校验说明及 HTTP/1.1 通信契约。快速上手与磁盘布局概览请参见根目录 [README](../README.md)，底层事务恢复与架构约束详见 [系统设计规格书](../zxs-design-document.md)。

---

## 一、桌面客户端与工作区命令（`zxs-cli`）

### 1. 工作区与本机配置位置

- **工作区默认路径**：Windows 默认使用系统桌面下的 `zxs-s-workspace`；macOS 和 Linux 默认使用启动时的当前目录。
- **切换与搬移**：可在 `zxs-cli ui` 的「工作区 → 选择工作区」中选定任意已有目录并持久保存。命令行显式传入 `--workspace <目录>` 优先级最高；尚未保存工作区位置时可用环境变量 `ZXS_WORKSPACE` 指定默认值。搬移工作区时先关闭客户端与编辑器，用系统文件管理器移动含 `.zxs/` 在内的整个目录，再重新选择新位置。每次检出或提交成功后，工作区索引都会保存这一版的文件摘要。遇到索引损坏或格式无法读取时，可在新的空工作区检出，再从原目录核对、拷贝未提交的修改。
- **桌面本机配置目录**：Linux `~/.config/zxs/`（或 `$XDG_CONFIG_HOME/zxs`）· macOS `~/Library/Application Support/ZXS/` · Windows `%APPDATA%\ZXS\`（可用 `ZXS_CONFIG_DIR` 覆盖），存放 `profile.json` 与 `workspace-location.json`。服务器口令以明文保存于 `profile.json`；Linux 和 macOS 使用 `0600`，Windows 沿用用户配置目录权限。

文件名、目录名、盘名、ZIP 成员名及标签支持 ASCII 英文字母、数字、普通空格、`- _ . ( )`、基本汉字、平假名、片假名及 `々 ー ・`。文件名和目录段还允许 `` !#$%&'+,;=@[]^`{}~ ``，例如 `資料 (1).txt` 和 `vendor,board+rev2.yaml`。每个文件名或目录段最长 255 个 UTF-8 字节，首尾空格、末尾句点、Windows 设备名和项目保留名 `.zxs` 会被拒绝。标签保留原有空格。

名称按原始 UTF-8 字节精确匹配。在区分大小写的卷上，`Photo.jpg` 和 `photo.jpg` 是两个文件。导出到将两个名字视为同名的卷时，客户端报告冲突并保留已有内容。名称含非法字符时，服务端返回 HTTP `400` 和 `invalid_name`，可根据提示手动修改名称后重试。 [完整命名规则](../zxs-design-document.md#31-标识符命名空间与网络边界)

### 2. 常用子命令速查

| 命令 | 行为与关键选项 |
| --- | --- |
| `login [http://host:port]` / `logout` | 验证并保存服务器地址与口令（默认 `http://127.0.0.1:7738`，支持标准输入管道或 `ZXS_PASSWORD` 传口令）；`logout` 清除本机保存的登录凭据。 |
| `ui` | 在 `127.0.0.1` 随机端口启动本机管理网页并以一次性令牌打开默认浏览器，提供文件浏览、全库搜索、标签编辑、历史恢复、工作区提交与回收站管理。 |
| `ls [/盘/目录] [--q <词>] [--tag <标签>] [--cursor <游标>] [--limit <条数>]` | 指定目录时列出该目录下的文件与直接子目录；省略目录时跨全盘检索容器。 |
| `checkout <id> [--version <N>] [--to <本地路径>] [--backup]` | 检出容器到工作区。默认按服务端当前路径落盘，已自定义路径的追踪项沿用原本地路径。恢复旧版后按本地待提交修改保留，显式 `commit` 才发布新版；本地有未提交改动时加 `--backup` 先备份再恢复。 |
| `status` | 利用文件大小与纳秒级修改时间快速扫描工作区，输出新增项、修改项、缺失项、中断检出项及被忽略的非法 `.zxsignore` / 符号链接提示。 |
| `sync [--folder /盘/目录] [--verify]` / `refresh` | `sync` 批量更新已追踪文件，加 `--folder` 递归检出并同步指定目录树。默认用版本及本地文件属性快速判断是否为 `current`，`--verify` 加做本地 BLAKE3 核验，回执以 `current_verified` 标明。覆盖或跟随远端移动前都会核对内容。`refresh` 快速同步后输出工作区状态。存在失败项时均返回非零退出码。 |
| `commit <本地路径> [--folder /盘] [--name <名>] [--tag <签>]` | 提交新增文件或为已追踪文件追加新版本（核对服务端回执 BLAKE3）。首次提交默认沿用工作区内的相对父目录；直接放在工作区根目录的文件须用 `--folder /disk1` 指定目标数据盘。网页「提交当前目录」还会复核大小与修改时间未变的追踪项，确保等长覆盖编辑不漏提。 |
| `commit <路径> --on-conflict <策略>` | 遇到远端版本推进或追踪路径变更时默认暂停提示：可用 `append` 追加到远端当前位置最新版、`new --name <新文件名>` 另存为新容器，或 `pull` 自动备份本地改动后拉取远端最新版。 |
| `init-bundle [本地目录]` | 在在线数据盘对应的工作区目录下初始化 ZIP 目录包。缺少 `.zip` 后缀时原地补齐并写入 `.zxsignore`（已有 `.zip`/`.ZIP` 保留原拼写），返回改名后的工作区相对路径。禁止在已有目录包内嵌套创建，忽略与独立追踪项重叠的手工 `.zxsignore`。 |
| `sync-delete <本地路径> [--expected-version <N>] [--expected-path <已确认的远端完整路径>]` / `untrack <本地路径>` | `sync-delete` 仅用于本地已缺失的追踪项，核对远端路径和版本后将整个容器及全部历史版本移入回收站并解除追踪。`untrack` 只解除本机追踪，保留本地原文件。 |
| `mkdir <目录>` / `mv-folder <原> <新>` / `rmdir <目录> [--recursive]` | 按路径逐级创建目录。同盘移动一次改名，跨盘移动由客户端逐个移动文件。普通 `rmdir` 删除空目录，加 `--recursive` 时先逐个回收文件，再删除空目录。 |
| `detail <id>` / `patch <id>` | `detail` 查看容器详情与历史版本；`patch` 用 `--folder`、`--name` 改路径，或用 `--tags`、`--clear-tags` 改标签。脚本可加 `--expected-path <完整原路径>`，将移动或改名限定在此前确认的位置。 |
| `recycle ls [--cursor <游标>] [--limit <条数>]` / `recycle move <id>` / `restore <回收ID> --folder <目录> [--name <名>]` / `recycle purge <回收ID \| --all>` | 查看在线回收盘记录、将容器移入回收站、还原到指定在线数据盘目录（分配新容器 ID，保留本地旧追踪项），或彻底清理单条/全部在线回收记录。 |

同步删除默认核对追踪版本。CLI 省略 `--expected-path` 时，镜像文件锁定原远端路径；自定义检出路径不能代表远端位置，客户端会先按容器 ID 查询当前远端路径再提交。脚本如需锁定此前确认的位置，请显式传入含文件名的完整远端路径。网页确认框会显示远端完整路径，路径或版本已变时需要重新确认。

桌面客户端执行首次提交、另存新文件、移动或还原时，会先确认指定的目标父目录，按需在数据盘下逐级创建。某一级被文件容器占用时，客户端停止该路径的操作并报告冲突位置。「提交当前目录」在这一批中复用已确认的目录，按容器 ID 成批查询已追踪文件的远端摘要，并逐个提交。报告中的「已创建空文件夹」只计入选的本地空目录。若发布时目标目录已被移走或删除，客户端报告失败，保留本地文件供确认后重试。

跨盘移动目录和递归回收先列出文件及子目录。跨盘移动要求目标根目录尚未存在，先建立新目录（含空目录），再逐个移动文件。递归回收逐个核对原路径和版本后回收文件。最后从最深的源目录开始删除空目录。文件路径、版本或目标占用发生冲突时，客户端记录该项，继续处理其他文件，并跳过受阻的源目录及其祖先。服务器确认目录非空时，也保留该目录并继续处理其他分支。回执列出已经完成的项目和待处理问题，CLI 有未完成项时返回非零退出码。连接中断等结果未确认的失败会结束本批，回执保留此前已确认的结果。

**中断后按回执逐项继续跨盘移动。** 不要把整个目录重新移入已存在的目标目录。CLI 可将 `mv-folder` 的标准输出保存为 JSON；即使退出码非零，也应先查看是否有 `tree` 回执。

1. `tree.files` 记录已确认的移动及新容器 ID，不再提交。`tree.uncertain_move` 是未收到可靠回执的单项；先查看 `tree.failure.reason` 中对源和目标的只读复核，再核对两处路径、容器 ID 和历史。名字、大小或内容相同都不足以认领新 ID；未查清前不要重试该项。
2. 只从 `tree.rejected_moves`（服务端明确拒绝）和 `tree.unattempted_moves`（尚未尝试）中选择待处理项。两者按原完整路径列出目标完整路径；按同一个键从 `tree.remaining_move_ids` 取原容器 ID。先排除冲突，确认仍在原服务器、目标父目录确实属于本次迁移，再逐项使用 `patch`。例如，`/disk1/项目/a.txt` 要移到 `/disk2/归档/a.txt`，先用原 ID 查看详情，再执行：

   ```sh
   zxs-cli detail "原容器ID"
   zxs-cli patch "原容器ID" --expected-path "/disk1/项目/a.txt" --folder "/disk2/归档"
   ```

   将 `原容器ID` 替换为回执中的值。`--folder` 只填目标父目录，文件名沿用原名。原 ID 已失效、原路径改变或目标已占用时，停止该项并重新核对，不改用同名替代文件的 ID。若再次丢失回执，按第 1 步核对。
3. 记下每次返回的新 ID，核对目标的版本和空目录。确认后从最深层开始用不带 `--recursive` 的 `rmdir` 删除空源目录；非空目录保留。缺少回执时应先检查两端的实际状态，不能推断整批尚未执行。

发起跨盘目录移动的工作区根据每份成功回执更新对应追踪 ID，并尽量跟随干净的本地文件。本地修改保留，镜像处理冲突随回执另行报告。其他工作区可同步目标目录以检出新 ID 对应的文件。

清空回收站时，客户端先翻完在线回收盘的列表，收集本次要删除的回收 ID。桌面端显示待删项数量并要求确认，CLI 以 `recycle purge --all` 的显式选项确认。客户端逐条彻底删除，清单确定后新回收的文件保留。遇到已删除的条目会跳过，遇到其他失败会停止并报告已删除和剩余的数量。已经成功的删除无法撤销。

桌面网页确认跨盘目录移动、递归回收或单文件回收后即可继续浏览，客户端在后台处理。单文件回收使用确认时的路径和版本。文件已移动或出现新版本时，服务端返回冲突，刷新后可以重新确认。

---

## 二、服务端离线运维与存储恢复（`zxs`）

生产部署时，由管理员在库根下创建各盘的一级挂载目录，完成挂载并确认服务账号可写。首次在 Linux 上以服务账号运行 `zxs-prepare init-library`。建库需要至少一块已准备的数据盘和一块已准备的回收盘，各盘使用不同的目录名。首次启动时扫描正式目录并建立索引。[磁盘准备与挂载说明](../tools/zxs-prepare/README.md#linux-专用子目录)

```sh
printf '%s\n' '<初始口令>' | zxs-prepare init-library --data-dir /srv/zxs/data
zxs serve --data-dir /srv/zxs/data
```

执行任何离线维护子命令前须先停止正在运行的 `zxs serve`。所有服务端命令使用 `--data-dir`（或 `ZXS_DATA_DIR`）定位库根，并取得进程排他文件锁 `<DATA_DIR>/.zxs/.lock`。

```sh
zxs --data-dir /srv/zxs/data verify
printf '%s\n' '替换成你的新口令' | zxs --data-dir /srv/zxs/data reset-password
```

- **导入现有文件**：把待导入目录放入客户端工作区对应的数据盘目录，在客户端选择「提交当前目录」。服务端没有本机导入命令。
- **监听地址**：`zxs serve --listen <IP:端口>` 覆盖配置中的监听地址。
- **启动与接盘**。启动和 `verify` 都扫描库根的一级子目录，按 `.zxs/disk.toml` 发现在线盘并读取 `kind` 分类。缺少标记的目录跳过。标记无效或盘 ID 重复时报告错误。启动时锁定在线数据盘，同步在线盘的文件系统，再扫描正式目录建立内存 SQLite 索引。索引建立后，逐盘创建或确认 `.zxs/staging/`，并清理其中的暂存内容。客户端根目录显示本次发现的数据盘。增减磁盘时先停服，完成挂载变更后重启。
- **配置**。`<DATA_DIR>/.zxs/config.toml` 保存 `listen` 和 `password_hash`。
- **版本号**。服务端和准备工具从 `v000001` 等目录名读取版本号。版本目录内的 `.zxs` 保存 `created_at`、`name_at_commit`、`size` 和 `blake3`。HTTP 回执及历史详情仍用 `version` 返回版本号。旧盘面若在版本 `.zxs` 内保存 `version`，当前程序会报告元数据格式错误。
- **移动与回收**。同盘改名保留容器 ID 和更新时间。跨盘移动、回收和还原先回读校验目标，再发布并同步，随后移走源。每块盘使用自己的 `.zxs/staging/` 存放待发布与退役内容。归档批次名为 `<Unix秒>_<回收ID>`，其中的 `.zxs` 记录回收时的容器目录名。还原和彻底删除核对归档摘要及目录内容，发现分歧时保留归档。跨盘目标和还原后的容器分配新 ID。若断电时源和目标都在正式目录，重启后两边都可查询。
- **异常恢复与核验**。恢复按正式目录中的实际版本重建。若裁剪中断，已经移出正式目录的版本纳入暂存清理，仍在正式位置的版本可以继续访问。文件系统同步或正式目录扫描失败时保留暂存并报告错误。`verify` 以 `Data disks:` 和 `Recycle disks:` 列出发现的盘名，无盘显示 `(none)`。它核对各版本原件的 BLAKE3，报告版本目录里多出的条目，核验成功后输出 `Verified N versions`。核对整版或整容器丢失时可对照独立备份。

### 双根库改用同一根目录

以下挂载步骤以当前盘面格式为前提。

先停服，沿用原数据根和已有数据盘的挂载名。将现有回收盘改挂到同一库根的一级子目录，例如从 `/srv/zxs/recycle/rec1` 改挂到 `/srv/zxs/data/rec1`。如果目标名已被某块盘占用，为回收盘另选挂载名。更新系统挂载配置和启动命令，移除 `--recycle-dir` 与 `ZXS_RECYCLE_DIR`。从 `<DATA_DIR>/.zxs/config.toml` 删除 `recycle_dir` 及尚存的 `data_disks`、`recycle_disks` 列表。运行 `zxs --data-dir <库根> verify`，核对 `Data disks:` 和 `Recycle disks:` 列出的盘名与计划上线的盘一致，再启动服务。

### 在准备工具中裁剪历史

当前源码的完整版准备工具在 Linux、macOS 和 Windows 上均可离线查看历史、裁剪和重新编号。将已准备的数据盘挂载到系统可读写的位置，提供盘根目录和容器在盘内的相对路径。数据盘仍由服务端使用时先停服，工具和服务端通过盘上的 `.zxs/disk.toml` 互斥。本机网页的「离线裁剪历史版本」也支持读取历史并确认操作。[各平台用法](../tools/zxs-prepare/README.md#离线裁剪历史版本)

```sh
zxs-prepare prune /mnt/disk1 资料/初稿.txt --retain-from 3
zxs-prepare prune /mnt/disk1 资料/初稿.txt --renumber
```

第一条命令保留实际存在的第 3 版及之后的版本，永久删除更早版本。指定的首保留版须存在，最新版始终保留。第二条命令将全部现存版本按原顺序重新编号为 v1、v2、v3……。发生重新编号时会生成新容器 ID，旧版本链接失效，已检出的本地文件仍在原处。

也可以一次完成裁剪和重新编号。先用 `--inspect` 查看原容器 ID 与版本，再同时指定 `--retain-from`、`--renumber` 和 `--expected-id <原容器ID>`。重编号先发布新容器 ID，再逐个移动版本目录，版本元数据与原件随目录一起移动。命令报错时，先用 `--inspect` 核对当前容器 ID 和现存版本，再决定如何继续。

### 升级到 v1.0.4

已有库请先用原版本完成待处理操作，停服后运行该版本的 `verify`，并备份数据盘、回收盘、库配置和客户端工作区。

旧版盘面如果仍在各版本的 `.zxs` 中保存 `version` 字段，v1.0.4 会拒绝该元数据。保留原库和原版程序查阅历史、标签与回收项。在独立位置按共用库根建库，将所需版本的原件复制到新盘并导入。导入的文件从 v1 开始，分配新容器 ID，客户端在新的工作区检出。已经符合新版盘面格式的双根库可按本节的「双根库改用同一根目录」调整挂载。

### 升级到 v1.0.0

- **已有 v0.5.0 库**。完成正在进行的写入并正常停服，再更新服务端、桌面客户端和准备工具。v1.0.0 沿用原有配置、数据盘、回收盘和工作区，可直接运行 `zxs --data-dir <数据根> serve`。若要离线核验，先运行 `zxs --data-dir <数据根> verify`。若版本目录中有原件及 `.zxs` 之外的内容，核验会报告其路径并保留现场。
- **已有 v0.5.0 之前的库**。用原版程序完成恢复和核验，保留旧库与旧工作区，用 1.0.0 在独立位置新建库并导入所需原件。导入的文件获得新容器 ID，从 v1 开始。旧历史、标签和回收项可用原版程序继续查阅。下节解释盘面差异及按原件导入的步骤。 [建库命令](../README.md#快速开始)

### 从 v0.4.0 升级到 v0.5.0

**已有内容的 v0.4.0 库需要另建新库。** v0.4.0 的容器元数据含 `first_retained_version` 和 `latest_version`，回收批次以日期命名。v0.5.0 从实际版本目录确定历史，回收批次按 Unix 秒和回收 ID 命名。新版无法直接打开旧容器和回收项，也没有自动转换旧库的命令。

1. 用 v0.4.0 完成进行中的操作及恢复，接回要迁移的磁盘，正常停服后用旧版 `zxs --data-dir <旧数据根> verify` 核验。保留完整的数据根、回收根、旧版程序和工作区，以便按原 ID 查阅历史、标签和回收项，或取回本地未提交的修改。
2. 在独立位置准备新的数据盘和回收盘。把要迁入的版本原件按所需目录和文件名复制到新数据盘，使用 0.1.10 的 `zxs-prepare prepare` 转换为首版。空盘使用 `zxs-prepare init`。在 Linux 上对新根目录运行 `zxs-prepare init-library`，再用 v0.5.0 的 `zxs verify` 和 `zxs serve` 指向新数据根核验并启动。每次启动都从在线盘建立内存索引。 [建库命令](../README.md#快速开始)
3. 用 v0.5.0 桌面客户端连接新库，在新的空工作区检出并核对文件，再拷回需要的本地修改。导入的文件从 v1 开始并取得新容器 ID。需要的新库标签可在核对后添加，旧版历史和回收项仍可在保留的 v0.4.0 库中查阅。

### 从 v0.3.0 升级到 v0.4.0

1. 正常停止旧版服务，沿用现有配置、数据盘、回收盘和服务端索引，用 v0.4.0 启动服务，并同步更新各台机器的客户端。
2. 客户端改用了新的工作区跟踪格式。保留旧工作区（含 `.zxs` 和备份），在新版客户端选一个新的空目录，重新检出需要的文件。核对并拷回旧目录里的未提交修改和只保存在本机的文件。

### 从 v0.2.0 升级到 v0.3.0

1. 停止旧版服务并接回涉及未完成操作的磁盘。若服务端 `<DATA_DIR>/.zxs/inflight/` 中仍有待恢复事务，先用写入该记录的版本完成恢复并正常停服。用旧版 `zxs verify` 核对原件、历史及回收项，检查通过后继续升级。
2. 在服务停用期间，将服务端 `<DATA_DIR>/.zxs/index.sqlite` 移到备份位置。若仍有 `index.sqlite-wal` 或 `index.sqlite-shm`，也一并移到同一备份目录。保留磁盘上的原件及元数据、服务端配置和客户端工作区（含 `.zxs/workspace.sqlite`）。
3. 使用 v0.3.0 运行 `zxs --data-dir <DATA_DIR> verify`，检查通过后启动 v0.3.0 服务并更新所有客户端。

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
- **发行标签**。标签须与对应 `Cargo.toml` 版本一致。盘面格式变更时随联合标签同步发行服务端与准备工具。联合发行提供 Windows x64、macOS ARM64、Linux x86_64 的桌面客户端和准备工具，以及 Linux x86_64 服务端。归档中的 `BUILD.txt` 记录版本、提交与编译器信息，发布页的 `SHA256SUMS` 列出七个发布包的校验值。

---

## 四、HTTP/1.1 通信契约

以下契约对应当前源码。自建客户端须在上传、移动或还原前创建所需的父目录，并在追加版本时携带已确认的完整原路径。

同一容器的写入按序发布。例如两个客户端从同一版追加时，先成功的一方推进版号，另一方收到 `409`。客户端根据成功回执更新工作区。 [发布与锁边界](../zxs-design-document.md#34-发布移动与裁剪) · [服务端操作流程图](server-flow.png)

服务端使用明文 HTTP，只部署在可信局域网内，或通过 VPN 访问。除 `POST /sessions` 外，下表所有接口通过 `Authorization: Bearer <token>` 鉴权，令牌须放在此请求头。登录使用 Argon2id 校验口令，签发以 64 个小写十六进制字符表示的 256 位令牌。会话无定时过期，登出只撤销当前会话，服务端停止时全部会话失效。重启后，桌面客户端收到 `401` 会用已保存的口令重新登录，如口令已变更则需输入新口令。主动登出时桌面客户端清除本地凭据，撤销请求收到 `401` 时视为会话已经失效。

带 JSON 请求体的接口使用 `Content-Type: application/json`。这类请求体的上限为 1 MiB，标签更新上限为 2 MiB。JSON 和查询参数拒绝未知字段。

流式上传请求体为 `application/octet-stream`，必带 `Content-Length`（支持 `0` 字节空文件）与 `Zxs-Params`（无填充 Base64URL 编码的 UTF-8 JSON），可选附带 `Zxs-Blake3`（64 个小写十六进制字符），供服务端在发布前校验正文哈希。支持 `Expect: 100-continue` 预检。`Zxs-Params` 编码后最多 120 KiB，超过上限返回 `400 invalid_request`。请求头过大时，HTTP 层可在路由前直接返回 `431`。代理也可能限制单个请求头或全部请求头的大小。

桌面客户端会为可编辑的散文件计算并提交摘要，私有暂存的目录包可单遍流传并核对回执。客户端读不到声明的正文长度时中止上传。发送完正文后，桌面客户端最多等 5 分钟接收回执的响应头。上传成功但回执丢失时，客户端重试核对远端最新 `latest_blake3`，内容一致直接认领。

容器列表和回收站列表的默认页长是 100 条。`limit=0` 返回 `400 invalid_request`，超过 256 时按 256 条返回。翻页时沿用同一查询条件，将 `next_cursor` 原样传入下一次请求的 `cursor`。`next_cursor` 为 `null` 表示到达末页。无效游标返回 `400`，容器游标超出查询范围时返回 `400 invalid_request`。升级后从第一页重新查询。翻页期间改名可能导致同一容器再次出现，桌面界面按容器 ID 以新记录替换旧记录。

| 方法与路径 | 请求参数与响应摘要 |
| --- | --- |
| `POST /sessions` | JSON `{"password":"…"}`。成功返回 `201` 和 `{"token":"…"}`，响应带 `Cache-Control: no-store`。 |
| `DELETE /sessions/current` | 撤销请求头指定的会话，成功返回 `204`，正文为空。 |
| `POST /containers` | 上传首版。`Zxs-Params` 包含 `folder`、`name` 和可选的 `tags`。服务端在接收正文前和发布前都核对目标目录与名称。成功返回 `201` 和 `{container, version}`。 |
| `POST /containers/{id}/versions` | 追加 `latest_version + 1`。`Zxs-Params` 须带 `expected_version` 与 `expected_path`（已确认的完整原路径，含文件名）。任一字段缺失返回 `400`。路径或版本已变化返回 `409`。成功返回 `201` 和 `{container, version}`。 |
| `PATCH /containers/{id}/tags` | JSON 必填 `add`、`remove` 两个数组，重复项按集合处理，同一标签出现在两组时返回 `400`。成功返回 `200` 和容器摘要。无实际变化时返回原摘要。 |
| `POST /containers/{id}/move` | JSON 必填 `from`、`to` 两条完整路径，均含文件名。原路径发生变化返回 `409`。成功返回 `200` 和容器摘要，同盘保留原 ID 和更新时间，跨盘分配新 ID。 |
| `GET /containers` | 返回 `200` 和 `{containers, next_cursor}`。`folder` 默认精确匹配，`folder=/` 在非递归模式下返回空列表。`recursive=true` 列出指定目录及其子树，须同时提供 `folder`。未指定目录时跨全库查询。直接目录按文件名升序，递归和全库按完整逻辑路径升序，均按原始 UTF-8 字节比较。`q` 对文件名做区分大小写的字面子串匹配，`tag` 精确匹配标签。也可单独传逗号分隔的 `ids` 查询至多 100 项，缺项省略，顺序未指定。 |
| `GET /containers/{id}` | 返回 `200` 和 `{container, versions}`，`versions` 按版号升序。查看历史、指定版本检出和恢复中断检出均使用此接口。 |
| `GET` 或 `HEAD` `/containers/{id}/versions/{version}/payload` | 校验原件路径末级为普通文件且长度与索引一致。`GET` 返回 `200` 和完整原件，`HEAD` 返回 `200` 和相同的响应头，正文为空。两者都忽略 `Range` 和 `If-Range`。排队下载取得传输名额后重新定位并打开原件，索引中找不到该容器或版本时返回 `404`。 |
| `DELETE /containers/{id}` | 将单个容器移入回收站。可传 `expected_version` 和 `expected_path`（完整原路径）作为查询参数。前置条件不匹配返回 `409`。成功返回 `200` 和 `{recycle, recycle_disk, container}`。 |
| `GET /recycle` | 支持 `cursor`、`limit`，返回 `200` 和 `{entries, next_cursor}`。跨回收盘按 `recycled_at` 倒序，同一时间按 `recycle_id` 倒序。 |
| `POST /recycle/{id}/restore` | JSON 必填 `folder`，可选 `name`，省略时沿用归档名称。目标被占用返回 `409`。成功返回 `200` 和还原后的容器摘要，分配新容器 ID，保留历史与标签。 |
| `DELETE /recycle/{id}` | 彻底删除指定回收记录，成功返回 `200` 和 `{"purged":1}`。清空回收站由客户端先从 `GET /recycle` 收集回收 ID，再逐条调用此接口。 |
| `GET /folders?folder=<路径>[&recursive=true]` | 返回 `200` 和 `{folders: [{folder}, …]}`，包含空目录。默认列直接子目录，查询 `/` 时列数据盘根。`recursive=true` 列出子树中的目录。 |
| `POST /folders` | JSON `{folder}`，在已有父目录中创建一级目录。新建返回 `201`，精确同名的目录已存在时返回 `200`，响应正文均为 `{folder}`。 |
| `PATCH /folders` | JSON `{from,to}`，同盘移动目录。目标不能是源目录的后代，移动后的完整逻辑路径最长 1024 个 UTF-8 字节。成功返回 `200` 和 `{folder}`，其中 `folder` 为目标路径。 |
| `DELETE /folders?folder=<路径>` | 删除空目录，成功返回 `200` 和 `{folder}`。目录非空返回 `409`。 |

容器摘要含 `container_id`、`folder`、`name`、`tags`、`latest_version`、`latest_blake3`、`created_at` 和 `updated_at`。`{container, version}` 回执及历史列表中的版本记录含 `version`、`created_at`、`name_at_commit`、`size`（字节）和 `blake3`。回收记录中的 `recycle` 含 `recycle_id` 和 `recycled_at`，`recycle_disk` 为回收盘名。归档的 `container` 摘要省略 `folder`。时间戳为 Unix 秒，容器 ID 与回收 ID 均为 32 个小写十六进制字符。

下载响应含 `Content-Type: application/octet-stream`、完整的 `Content-Length` 和强 BLAKE3 `ETag`（双引号内为 64 个十六进制字符）。`Content-Disposition` 使用 `inline` 和 UTF-8 `filename*` 提供提交时的名称，还带 `Cache-Control: private, no-store`、`Referrer-Policy: no-referrer` 和 `X-Content-Type-Options: nosniff`。普通最新版检出用 `?ids=<id>` 读取摘要，按 `latest_version` 下载并核对 `latest_blake3`。

创建首版、移动文件或目录、还原回收项和新建目录，都要求目标的直接父目录已存在且拼写一致。自建客户端如需创建 `/disk1/资料/草稿`，先向 `POST /folders` 提交 `{"folder":"/disk1/资料"}`，收到 `200` 或 `201` 后再提交 `{"folder":"/disk1/资料/草稿"}`。每一级创建成功后会独立保留。索引缺少直接父目录或盘上的对应目录已不存在时返回 `404 not_found`。直接父目录或目标位置发生占用冲突时返回 `409`。客户端逐级检查或创建目录时可定位更上层的冲突。首版发布时若目标目录已被移走或删除，先确认目标位置，再决定是否重新提交。目录按路径识别，发布前已在同一路径按相同拼写重建目录时，可向该目录发布。旧客户端若仍发送 `require_folder` 会收到 `400`，适配时应移除此字段。

回收时，服务端从本次启动发现的回收盘中筛出身份匹配且能读取可用空间的盘，选择可用字节最多的一块。没有这样的盘时返回 `507 recycle_storage_offline`。可用字节少于所有版本的原件总大小，或复制归档时磁盘空间不足，返回 `507 recycle_storage_full`。其他磁盘写入遇到空间不足可返回 `507 storage_full`。

照片、视频和音频请完整检出后，通过系统文件管理器或桌面端「打开」使用本地默认应用。HTTP 下载地址提供完整文件，适合先下载再播放。

**处理写入冲突**

例如，用户看到容器位于 `/disk1/资料/初稿.txt`，希望将其更名为 `定稿.txt`。自建客户端向 `POST /containers/{id}/move` 发送以下 JSON，`from` 取自用户确认时看到的摘要。

```json
{"from":"/disk1/资料/初稿.txt","to":"/disk1/资料/定稿.txt"}
```

命令行可执行 `zxs-cli patch <id> --name 定稿.txt --expected-path /disk1/资料/初稿.txt`。省略 `--expected-path` 时，CLI 在本次路径修改前按 ID 读取摘要，自动填入当时的完整原路径。桌面网页使用打开编辑对话框时所选行的路径。如果其他客户端随后移动了文件，刷新列表并核对新位置后再提交。

标签更新的 JSON 请求体上限为 2 MiB，可同时容纳新增和移除的标签。每份落盘的容器元数据上限为 1 MiB。桌面网页从打开标签编辑器时的集合计算改动，CLI 从本次命令读到的集合计算改动。例如两台机器分别新增「财务」和「归档」，两次请求完成后会保留两个标签。

HTTP `409` 的 JSON 响应包含 `code` 与 `message`，部分冲突另含 `reason`。客户端可以按下表处理。缺少 `reason` 或遇到未知值时，按通用冲突显示 `message`。

| `reason` | 客户端处理 |
| --- | --- |
| `path_changed` | 重新读取容器位置并请用户确认新位置，再决定是否提交修改。 |
| `version_changed` | 重新读取最新版号，让用户核对追加或回收的依据。 |
| `target_occupied` | 刷新目标目录，提示另选位置或名称。 |
| `folder_not_empty` | 刷新目录内容。用户确认后，可列出子树并逐个回收容器，再删除空目录。 |

**处理其他错误**

服务端业务错误的 JSON 响应包含 `code` 和 `message`。例如请求无效用 `400 invalid_request`，名称不合法用 `400 invalid_name`，记录不存在用 `404 not_found`，鉴权失败用 `401 unauthorized` 并带 `WWW-Authenticate: Bearer`。HTTP 层也会直接拒绝无效请求，客户端应能根据状态码处理缺少 JSON 正文的响应。`HEAD` 响应正文为空。

访问启动时发现的磁盘时，若身份检查失败，相关请求返回 `503 disk_unavailable`。服务健康时，纯索引查询仍可以返回已提交的元数据。涉及挂载变更时先停服。

单次请求也可能返回 `503 recovery_required`，例如原件类型异常或长度与索引不符。磁盘发布或索引提交失败导致整个服务进入恢复状态时，后续请求可持续收到 `503 recovery_required`。服务端首次进入该状态会写下 `entering recovery mode` 日志，其中包含事务 ID、失败阶段和原始错误。修复故障后重启，服务端从在线盘的正式目录重建索引。
