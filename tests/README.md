# zxs-s 行为测试

从仓库根目录运行 `python3 tests/run.py`。Linux 默认依次运行 Rust、系统集成、原生桌面和 Chromium 测试。macOS 和 Windows 默认运行 Rust 和原生桌面测试。测试使用自动分配的回环端口、临时工作区、临时配置和专用数据盘。

## 运行方式

| 要验证的范围 | 命令 |
| --- | --- |
| Vendor 清单、格式、严格 Clippy、Rust 单元测试、调试构建（含最小版磁盘准备工具） | `python3 tests/run.py --suite rust` |
| Linux 服务端、CLI 和数据完整性 | `python3 tests/run.py --suite integration` |
| 单个集成测试分片（不含冒烟脚本） | `python3 tests/run.py --suite integration --integration-shard 1/4` |
| Linux 跨文件系统回收、还原和移动 | `python3 tests/run.py --suite integration --recycle-parent /dev/shm` |
| 单独运行冒烟及跨文件系统回归 | `python3 tests/run.py --suite smoke --recycle-parent /dev/shm` |
| 原生桌面历史恢复、跨盘路径、目录包和磁盘准备 | `python3 tests/run.py --suite desktop` |
| Chromium 中实际点击和文件保存 | `python3 tests/run.py --suite browser` |

可重复传入 `--suite`。Python 需要 3.11 或更新版本。集成与浏览器测试使用 `rust` 生成的调试二进制。外部构建可通过 `ZXS_SERVER_BIN`、`ZXS_CLIENT_BIN` 和 `ZXS_PREPARE_BIN` 指定绝对路径。

显式传入 `--recycle-parent /dev/shm` 时，跨文件系统用例把另一文件系统中的临时目录绑定挂载到测试库根下的回收盘位置。跨文件系统冒烟也会把第二块数据盘挂在另一文件系统上，验证移动后仍能读取全部版本。测试结束后卸载这些临时盘。运行该选项需要在 Linux 上允许非交互式执行 `sudo -n mount --bind` 和 `sudo -n umount`。默认测试无需挂载权限。

Linux 的同设备 bind mount 检出回归需要临时挂载权限。构建后可在隔离挂载命名空间运行：

```sh
ZXS_TEST_BIND_MOUNT=1 PYTHONPATH=tests unshare -Urm -- python3 -m unittest \
  test_workspace_identity.WorkspaceIdentity.test_checkout_updates_files_on_a_same_device_bind_mount
```

ZIP64 大成员用例单独运行，不纳入默认 CI。先完成 Rust 构建，再在 Linux 上运行
`TMPDIR=/path/to/scratch python3 tests/zip64_bundle.py`。临时盘需支持稀疏文件并至少空闲 6 GiB。
用例提交、检出一个超过 4 GiB 的文件，并核对完整 SHA-256。

Chromium 需要 Node.js 22 及 Playwright。使用项目锁定的测试依赖，也可用 `ZXS_CHROMIUM_EXECUTABLE` 指定已安装的 Chromium。

```sh
npm --prefix tests ci --ignore-scripts
cd tests
npx --no-install playwright install --with-deps --only-shell chromium
cd ..
python3 tests/run.py --suite browser
```

GitHub Actions 在 Linux x86_64 和原生 ARM64 上各构建一次调试二进制，分别启动本架构的四个集成分片和冒烟作业。Linux x86_64 同时并行运行六个 Chromium 分片。可用 `ZXS_BROWSER_SHARD=1/6` 单独运行一个分片，子测试随父测试一起运行。联合发布复用同一提交在 `main` 上通过的完整 CI，缺少通过记录时会运行发布验证。

## 存储基准

在 Linux 的临时库上启动新服务进程并调用 `PATCH /folders`，测量同盘、等长名称的目录改名。默认构建不采集分段计时。以下命令从仓库根目录运行，先构建完整版准备工具，再构建带计时的服务端：

```sh
(cd tools/zxs-prepare && cargo build --locked --offline)
(cd zxs-server && cargo build --release --locked --offline --features perf-timings)
ZXS_SERVER_BIN="$PWD/zxs-server/target/release/zxs" python3 tests/perf_storage.py \
  --scratch /path/to/scratch --sizes 100 1000 --versions 2 --archives 10 --starts 5 --moves 4
```

`--scratch` 指向已有、可写且有足够空间和 inode 的测试目录。脚本只在新建的临时子目录内生成与清理样本，使用空原件，每 100 个容器分为一组。所有样本都在同一文件系统，默认不清空页缓存；服务端启动时照常对所在文件系统执行 `syncfs`。大规模测试建议独占测试盘，先小规模试跑。每种规模输出一行 JSON，每项含样本数和最近秩 p50、p95。小样本 p95 可能等于最大值。

- 启动：`process_to_listen_ms` 为启动进程至读取监听日志，`load_ms` 为加载索引及前后处理。明细包含 `syncfs_ms`（含盘身份核对）、`live_ms` 和 `archives_ms`（目录枚举）、`metadata_ms`（读容器与版本快照）、`index_ms`（建库、写入、提交及其余循环开销）、`staging_ms`（暂存清理）。`startup_peak_rss_mib` 是登录前读取的服务进程 VmHWM，不等同于常驻传输缓冲。
- 每次启动后改名 `--moves` 次。区分 `rename_ms`（磁盘改名及父目录同步）、`update_ms`（索引事务）和 `request_ms`（本机请求全程，含校验和回执）。三者分别统计，分位数不能直接相加。

## 覆盖与断言

| 行为 | 覆盖内容 | 用例 |
| --- | --- | --- |
| 磁盘发现和离线运维 | 初始化、非空目录拒绝、盘身份核对、在线独占锁、导入、巡检、在线盘索引重建、离线盘接回、扫描失败时保留暂存 | `smoke.py`、`regressions.py`、`test_disk_preparation.py`、`test_server_behavior.py` |
| 磁盘准备交接 | 准备中断后跳过未发布盘，完成准备后按原 ID 发现磁盘，读取首版与 ZIP，共用的 UTF-8 路径边界 | `test_disk_preparation.py` |
| HTTP 与会话 | 登录、单会话撤销、服务重启、口令变更、未授权的原件及写入、HEAD、完整正文、强 ETag、零字节和忽略区间请求头 | `smoke.py`、`regressions.py`、`test_server_behavior.py` |
| 目录、检索与元数据 | 原始 UTF-8 拼写、字符白名单及目标卷名称冲突、空目录、路径层级、重命名、标签筛选、跨盘查询、字面子串搜索、回收游标所在记录后继续分页、批量 ID | `smoke.py`、`regressions.py`、`test_server_behavior.py`、`browser.mjs` |
| 追加及数据完整性 | 必填原路径、同基线的并发追加、上传中改名、完整下载时跨盘移动并追加、上传校验、中断清理、重试认领、损坏与缺版，核对 HTTP 正文及实际磁盘文件 | `smoke.py`、`regressions.py`、`test_server_behavior.py`、Rust 单元测试 |
| 移动、删除和回收 | 同盘目录移动、空目录删除、客户端逐项跨盘移动和递归回收、并发路径变更、部分失败回执、撞名后另存还原、客户端分页清空、跨文件系统复制、断电恢复 | `smoke.py`、`regressions.py`、`test_server_behavior.py`、`test_cross_disk_client.py`、`test_recycle_client.py`、`browser_recycle.mjs`、Rust 恢复用例 |
| 桌面工作区 | 本地新增、空目录、目录提交部分成功后重试、切换工作区、历史恢复与已清理版本、备份冲突、子树路径占用、远端版本倒退或同号异哈希、下载失败后重试 | `test_workspace_behavior.py`、`platform_history.py`、`workspace_selection.py`、`browser.mjs` |
| 文件传输 | 限速上传和下载的进度与速率、终端 stdout JSON、下载字节和零字节文件 | `test_transfer_behavior.py`、`smoke.py`、`browser.mjs` |
| ZIP 工作区 | 明文标记、确定性打包、忽略项、本地解包及历史版本类型切换 | `smoke.py`、`regressions.py`、`browser.mjs`、Rust 单元测试 |

## 定位失败

Linux 的行为用例使用 `unittest` 输出单项名称和表格用例参数。可按模块、类或单项运行。运行前按上述方式构建调试二进制。

```sh
python3 -m unittest discover -s tests -p 'test_server_behavior.py' -v
PYTHONPATH=tests python3 -m unittest test_workspace_behavior.WorkspaceBehavior.test_moved_destination_preserves_untracked_occupant_and_custom_checkout -v
node --test --test-name-pattern='recycle view' tests/browser_recycle.mjs
```

涉及故障的用例同时检查操作结果、可见版本和保存字节。例如并发追加验证赢家的正文和连续版本号，断线上传检查暂存清理后可直接重试，跨盘恢复核对原改动的备份、目标文件及远端版本。性能用例以受控限速获得中间样本，速率不依赖运行机器的网卡额定带宽。
