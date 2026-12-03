import { $, action, busy, canReportDialog, canReportOwnDialog, closeDialog, create, dialog, field, getDialogVersion, isZipName, remotePath, show, time } from "./widgets.js";
import { withTransfer } from "./progress.js";

let target;
let recoverSession;
export const getTarget = () => target;

export function onSessionRejected(recover) {
  recoverSession = recover;
}

export function setTarget(current, keepNotice = false) {
  if (target?.key === current) return false;
  target = { key: current, recoveredFrom: keepNotice ? target : null, tagSaves: new Map() };
  closeDialog();
  $("transfers").replaceChildren();
  if (!keepNotice || $("notice").getAttribute("data-error") === "error") show("");
  return true;
}

export async function post(route, data, transfer = null, expectedTarget = null) {
  const headers = { "Content-Type": "application/json" };
  if (transfer) headers["X-ZXS-Transfer"] = transfer;
  if (expectedTarget) headers["X-ZXS-Target"] = expectedTarget;
  const response = await fetch(route, {
    method: "POST",
    headers,
    body: JSON.stringify(data),
  });
  const result = await response.json();
  if (!response.ok) {
    const { message, code, reason, expected_container } = result;
    throw Object.assign(new Error(message || "操作失败"), { code, reason, expected_container, status: response.status });
  }
  return result;
}

const changesFilePath = patch => Boolean(patch.name || patch.folder);
const showsFileFolders = (app, ...folders) => folders.includes(app.state.folder) ||
  Boolean($("search").value || $("filters").elements.tag.value);
const transferLabels = {
  checkout: "检出", commit: "提交", commit_directory: "提交目录", sync: "同步",
  restore: "还原", patch: "更新文件",
};
export function api(action, args = {}, expectedTarget = target, { recoverAfterCurrentDialog = false } = {}) {
  const label = action === "patch" && !changesFilePath(args.patch) ? null : transferLabels[action];
  const version = getDialogVersion();
  const send = id => post("/api", { action, ...args }, id, expectedTarget?.key);
  return (label ? withTransfer(label, send, action !== "restore" && action !== "patch") : send(null)).catch(async error => {
    const recoveryDialog = recoverAfterCurrentDialog ? getDialogVersion() : version;
    const current = () => expectedTarget === target && canReportDialog(recoveryDialog);
    if (error.status === 401 && action !== "login" && action !== "session" && current()) {
      await recoverSession(current);
    }
    throw error;
  });
}

async function update(app, action, args, shouldRefresh = () => true, refreshMissing = () => true) {
  const origin = target;
  const recoverAfterCurrentDialog = action === "recycle" || action === "move_folder" || args.recursive;
  const result = await api(action, args, origin, { recoverAfterCurrentDialog }).catch(async error => {
    if (origin === target && error.status === 404 && refreshMissing() &&
        ((app.state.view === "files" && ["patch", "recycle", "move_folder", "delete_folder"].includes(action)) ||
         (app.state.view === "recycle" && args.id && ["restore", "purge"].includes(action)) ||
         (app.state.view === "workspace" && ["checkout", "commit", "sync_delete"].includes(action)))) {
      await app.load(false, null);
    }
    if (origin === target) throw error;
  });
  const acknowledged = result && origin === target &&
    (["recycle", "restore", "purge", "move_folder", "delete_folder"].includes(action) || (action === "patch" && changesFilePath(args.patch)));
  if (origin === target && !result?.password_rejected &&
      (action !== "checkout" || app.state.view === "workspace") && shouldRefresh(result)) {
    const keepCurrentRead = action === "checkout" || action === "commit_directory" ||
      (action === "move_folder" && app.state.view === "files");
    await (keepCurrentRead ? app.loadAfterFolderChange() : app.load(false, null));
  }
  return origin === target || (acknowledged && target?.recoveredFrom === origin) ? result : undefined;
}

export function recoverAfterReport(result, origin = target) {
  if (result?.password_rejected) {
    const reportVersion = getDialogVersion();
    return recoverSession(() => origin === target && canReportDialog(reportVersion));
  }
}

export async function checkout(app, id, { version = null, to = null, choice = "if_clean" } = {}) {
  const { state } = app;
  const origin = { target, detailRequest: state.detailRequest, checkoutRequest: ++state.checkoutRequest, dialog: getDialogVersion() };
  try {
    const result = await update(app, "checkout", { id, version, to, choice });
    if (!result || state.checkoutRequest !== origin.checkoutRequest) return;
    const message = version === null ? "已检出 " + result.local : "已恢复 v" + result.version + " 到工作区 · " + result.local;
    if (target === origin.target) {
      show(message + (result.restored_from ? "，待提交" : "") + (result.backup ? "，备份位于 " + result.backup : ""));
      if (state.view === "files" && state.detailRequest === origin.detailRequest && state.selectedFile?.container_id === id) {
        void app.detail(id, false, false, null, { background: true }).catch(() => {});
      }
    }
  } catch (error) {
    if (target !== origin.target || state.checkoutRequest !== origin.checkoutRequest) return;
    const current = state.detailRequest === origin.detailRequest;
    if (current && error.status === 404 &&
        state.view === "files" && canReportDialog(origin.dialog)) {
      // Keep any refresh error from replacing the checkout error.
      void app.detail(id, false, false, null).catch(() => {});
    }
    if (choice !== "if_clean" ||
        !["checkout_conflict", "checkout_interrupted"].includes(error.code)) throw error;
    if (!current || $("form-dialog").open) return;
    dialog("本地文件有修改", [create("p", `备份当前修改后恢复${version === null ? "所选版本" : " v" + version}。`)], {
      label: "备份后恢复",
      submit: () => checkout(app, id, { version, to, choice: "backup" }),
    });
  }
}

export function syncDelete(app, entry, expected = entry.version) {
  const message = expected === entry.version
    ? "本地文件已删除或移走。确认后，将回收服务器上的 v" + expected + " 并解除本地追踪。"
    : "服务器上已有更新的 v" + expected + "。确认回收这个版本并解除本地追踪？";
  dialog("同步删除", [create("p", message)], {
    label: "移入回收站", danger: true, submit: async (_form, isOpen) => {
      const expectedTarget = target;
      try {
        const args = { path: entry.path, expected_version: expected, expected_container: entry.container_id };
        if (await update(app, "sync_delete", args)) show("原文件容器已移入回收站。");
      } catch (error) {
        if (error.reason !== "version_changed" || !isOpen()) throw error;
        const current = await api("summary", { id: entry.container_id }, expectedTarget);
        if (!isOpen() || current.latest_version === expected) throw error;
        syncDelete(app, entry, current.latest_version);
      }
    },
  });
}

export function untrack(app, entry) {
  dialog("解除追踪", [create("p", "解除「" + entry.path + "」的追踪后，本地文件和备份会保留。")], {
    label: "解除追踪", submit: async () => {
      if (await update(app, "untrack", { path: entry.path, id: entry.container_id })) show("已解除追踪。");
    },
  });
}

export function selectWorkspace(app) {
  dialog("选择工作区", [
    field("path", "工作区目录", { value: app.state.workspace, required: true, spellcheck: false }),
  ], { label: "保存",
    submit: (form, isOpen) => changeSession(app, "select_workspace", { path: form.get("path") }, isOpen),
  });
}

function confirmedInBackground(app, button, label, path, run) {
  closeDialog();
  const origin = target, version = getDialogVersion(), { browseVersion, selectionVersion } = app.state;
  const here = () => target === origin && version === getDialogVersion() && browseVersion === app.state.browseVersion &&
    selectionVersion === app.state.selectionVersion;
  return busy(button, async () => {
    try { await withTransfer(label + " · " + path, () => run(here, origin), false); }
    catch (error) {
      if (target !== origin) return;
      if (here()) dialog(label + "失败", [create("p", path)], { warning: error.message, dismiss: "关闭" });
      else show(label + "失败 · " + path + "。" + error.message, "error");
    }
  });
}

async function updateFolder(app, args, here) {
  const source = args.from ?? args.folder;
  const destination = args.from && remotePath(args.folder, args.name);
  const affects = () => {
    const { view, folder } = app.state;
    if (view !== "files") return view === "workspace" || !destination;
    if (showsFileFolders(app, source.slice(0, source.lastIndexOf("/")) || "/", source, destination)) return true;
    if (folder.startsWith(source + "/")) return true;
    return destination && (folder.startsWith(destination + "/") || destination.startsWith(remotePath(folder, "")));
  };
  const result = await update(app, destination ? "move_folder" : "delete_folder", args, affects, affects);
  return showPathUpdate(result, here, destination ? "移动" : "回收");
}

export function moveFolder(app, from) {
  const slash = from.lastIndexOf("/");
  const name = from.slice(slash + 1);
  const folder = from.slice(0, slash) || "/";
  const fields = pathFields(name, folder);
  dialog("移动或重命名文件夹", fields, {
    label: "保存", submit: async (form, isOpen) => {
      const args = { from, name: form.get("name"), folder: form.get("folder") };
      if (args.name === name && args.folder === folder) return;
      return updateFolder(app, args, isOpen);
    },
  });
}

export function deleteFolder(app, folder, button) {
  dialog("删除文件夹", [create("p", folder),
    field("recursive", "逐项回收目录内的文件并删除空目录。中途停止时，已回收的文件保留在回收站。", { type: "checkbox" }),
  ], {
    label: "删除", danger: true,
    submit: (form, isOpen) => {
      const recursive = form.has("recursive");
      const remove = here => updateFolder(app, { folder, recursive }, here);
      return recursive ? confirmedInBackground(app, button, "回收目录", folder, remove) : remove(isOpen);
    },
  });
}

const canShowPurgeReceipt = (origin, version) => target === origin ? canReportOwnDialog(version) : target?.recoveredFrom === origin;

export async function purge(app, entry = null) {
  const title = entry ? "彻底删除" : "清空回收站";
  const origin = target;
  let ids;
  if (!entry) {
    dialog(title, [create("p", "正在读取回收站中的项目…")]);
    const reading = getDialogVersion();
    try { ids = await api("recycle_ids", {}, origin); }
    catch (error) {
      if (target === origin && reading === getDialogVersion()) dialog(title, [], { warning: error.message, dismiss: "关闭" });
      return;
    }
    if (target !== origin || reading !== getDialogVersion()) return;
  }
  const item = entry?.container;
  const summary = item && [item.name, `v${item.latest_version}`, time(entry.recycle.recycled_at), ...item.tags].join(" · ");
  const message = summary ? `将彻底删除「${summary}」的全部版本。` : `将彻底删除本次列出的 ${ids.length} 项及其全部版本。`;
  dialog(title, [create("p", message)], { label: title, danger: true,
    submit: async () => {
      const version = getDialogVersion();
      if (!entry) return purgeSelection(app, ids, origin, version);
      const receipt = await update(app, "purge", { id: entry.recycle.recycle_id });
      if (receipt && canShowPurgeReceipt(origin, version)) show(`已彻底删除 ${receipt.purged} 项。`);
    },
  });
}

async function purgeSelection(app, ids, origin, version) {
  let purged = 0, remaining = ids.length, failure;
  for (const id of ids) {
    if (target !== origin) return;
    try { purged += (await api("purge", { id }, origin)).purged; }
    catch (error) {
      if (error.status !== 404) { failure = error; break; }
    }
    --remaining;
  }
  if (target === origin && failure?.status !== 401) await app.load(false, null);
  if (!canShowPurgeReceipt(origin, version)) return;
  const message = failure ? `已彻底删除 ${purged} 项，剩余 ${remaining} 项未确认。${failure.message}` : `已彻底删除 ${purged} 项。`;
  if (failure && version === getDialogVersion()) dialog("清理未完成", [create("p", message)], { dismiss: "关闭" });
  else show(message, failure ? "partial" : "success");
}

export function connect(app, server = app.state.server) {
  dialog("连接服务器", [
    field("server", "服务器地址", { value: server || "http://127.0.0.1:7738", required: true }),
    field("password", "口令", { type: "password", autocomplete: "current-password" }),
  ], { label: "登录",
    submit: form => changeSession(app, "login", { server: form.get("server"), password: form.get("password") }),
  });
}

async function changeSession(app, action, args, isOpen = () => true) {
  const origin = target;
  const session = await api(action, args);
  if (origin !== target || (session.target === origin?.key && !isOpen())) return;
  const { view, workspace, folder } = app.state;
  if (!app.setConnection(session) && action !== "select_workspace") show("");
  if (action === "select_workspace") return app.select("workspace");
  return app.select(view, view === "workspace" && session.workspace === workspace ? folder : undefined);
}

export function switchAccount(app) {
  if (!app.state.server) { connect(app); return; }
  dialog("断开连接", [create("p", "断开与 " + app.state.server + " 的当前会话。")], {
    label: "断开连接", submit: () => changeSession(app, "logout"),
  });
}

export function edit(app, container, bundle) {
  const title = bundle ? "移动或重命名目录包" : "移动或重命名文件";
  const expectedPath = remotePath(container.folder, container.name);
  dialog(title, pathFields(container.name, container.folder), { label: "保存", submit: async (form, isOpen) => {
    const patch = { name: form.get("name"), folder: form.get("folder") };
    for (const [field, value] of Object.entries(patch)) if (value === container[field]) delete patch[field];
    if (!Object.keys(patch).length) return;
    if (bundle && patch.name && !isZipName(patch.name)) throw new Error("目录包名称须以 .zip 结尾");
    patch.expected_path = expectedPath;
    const result = await update(app, "patch", { id: container.container_id, patch }, saved => {
      const { view, folder } = app.state;
      if (view === "workspace") return true;
      if (view !== "files") return false;
      const destination = saved.container.folder;
      return showsFileFolders(app, container.folder, destination) ||
        (patch.folder && destination.startsWith(remotePath(folder, "")));
    });
    return showPathUpdate(result, isOpen);
  } });
}

function pathFields(name, folder, directoryLabel = "目录路径") {
  return [
    field("name", "名称", { value: name, required: true }),
    field("folder", directoryLabel, { value: folder, placeholder: "/工作/资料", required: true }),
  ];
}

function showPathUpdate(result, isOpen, verb) {
  if (!result) return;
  const { tree, issues = [] } = result;
  const failure = tree?.failure;
  let message = verb === "回收" ? "已删除文件夹。" : "已保存。";
  if (tree) {
    message = `已${verb} ${tree.files.length} 个文件，已删除 ${tree.removed_folders.length} 个源目录。`;
    if (failure) message += `还有 ${tree.remaining_files} 个文件和 ${tree.remaining_folders} 个源目录未确认完成。`;
  }
  if (!failure && !issues.length) show(message);
  else {
    const title = failure ? "目录操作未完成" : "服务器已保存，本地镜像有待处理项";
    const details = [...(failure ? [failure] : []), ...issues].map(issue => issue.path + " — " + issue.reason);
    if (tree) details.unshift(message);
    if (isOpen()) dialog(title, details.map(text => create("p", text)), { dismiss: "关闭" });
    else show(tree ? details.join(" ") : title + "。", failure ? "partial" : "success");
  }
  return recoverAfterReport(result);
}

async function pruneWhenAvailable(id, prune, origin) {
  let delay = 250;
  while (origin === target) {
    try { return await api("prune", { id, prune }, origin, { recoverAfterCurrentDialog: true }); }
    catch (error) { if (error.status !== 409 || error.reason !== "container_busy") throw error; }
    await new Promise(resolve => setTimeout(resolve, delay));
    delay = Math.min(2000, delay * 2);
  }
}

function refreshPruneDetail(app, id, observed) {
  if (app.state.selectedFile?.container_id === id) {
    void app.detail(id, false, false, null, { background: true, observed }).catch(() => {});
  }
}

async function reviewPrune(app, file, button, boundary, origin, here) {
  const id = file.container_id;
  const path = remotePath(file.folder, file.name);
  const data = await api("detail", { id }, origin, { recoverAfterCurrentDialog: true }).catch(error => {
    if (target !== origin) return;
    if (error.status === 404) {
      refreshPruneDetail(app, id);
      show("服务器上的文件已不可用，无法继续裁剪。", "error");
    } else if (here()) {
      dialog("裁剪结果待核对", [create("p", path)], {
        warning: "暂时无法读取版本历史。服务器恢复后可再次核对。",
        label: "核对现状",
        submit: (_form, isOpen) => reviewPrune(app, file, button, boundary, origin, isOpen),
      });
    } else show("裁剪结果待核对 · " + path + "。请在服务器恢复后查看文件详情。", "partial");
  });
  if (!data || target !== origin) return;
  const first = data.versions[0]?.version, latest = data.versions.at(-1)?.version;
  if (first === undefined || latest === undefined) throw new Error("服务器未返回保留版本。");
  const current = `服务器当前保留 v${first}–v${latest}。`;
  refreshPruneDetail(app, id, data);
  if (first >= boundary) show(current + "所选范围已裁剪。");
  else if (boundary > latest) show(current + "原保留版本已不可用，请重新选择。", "partial");
  else if (here()) confirmPrune(app, data.container, button, { first, boundary, latest }, current);
  else show(current + "可以在文件详情重新确认裁剪范围。", "partial");
}

function confirmPrune(app, file, button, { first, boundary, latest }, current) {
  const id = file.container_id, path = remotePath(file.folder, file.name);
  const fields = [create("p", path, "meta")];
  if (current) fields.push(create("p", current));
  fields.push(create("p", `永久删除 v${first}–v${boundary - 1}，保留 v${boundary}–v${latest}。`));
  dialog(current ? "核对裁剪结果" : "确认裁剪历史", fields, {
    label: "永久删除", danger: true, submit: () => confirmedInBackground(app, button, "裁剪历史", path, async (here, origin) => {
      try {
        await pruneWhenAvailable(id, { first_retained_version: boundary,
          expected_first_retained_version: first, expected_latest_version: latest }, origin);
      } catch (error) {
        if (origin !== target) return;
        if (!error.status || error.status === 408 || error.status >= 500) {
          return reviewPrune(app, file, button, boundary, origin, here);
        }
        if (error.status === 404 && app.state.view === "files" && showsFileFolders(app, file.folder)) await app.load(false, null);
        if (error.reason === "version_changed") throw new Error("服务器上的历史已变化，请刷新后重新选择。");
        throw error;
      }
      if (origin !== target) return;
      show("历史版本已裁剪，本地文件已保留。");
      refreshPruneDetail(app, id);
    }),
  });
}

export function pruneHistory(app, id, versions, button) {
  const file = app.state.selectedFile;
  if (file?.container_id !== id) return;
  const first = versions[0].version, latest = versions.at(-1).version;
  const choice = field("boundary", "版本号或保留版数", { type: "number", required: true, min: 1, value: latest });
  const count = field("count", "按保留版数计算", { type: "checkbox" });
  dialog("裁剪历史", [choice, count], { label: "下一步", submit: form => {
    const value = Number(form.get("boundary"));
    const boundary = form.has("count") ? latest + 1 - value : value;
    if (!Number.isInteger(boundary) || boundary <= first || boundary > latest) throw new Error("请输入有效的保留范围。");
    confirmPrune(app, file, button, { first, boundary, latest });
  } });
}

export function editTags(app, container) {
  const expected = [...container.tags];
  dialog("编辑标签", [
    create("p", remotePath(container.folder, container.name), "meta"),
    field("tags", "标签，用逗号分隔", { value: expected.filter(Boolean).join(",") }),
    ...(expected.includes("") ? [field("keep_empty", "空标签", { type: "checkbox", checked: true })] : []),
  ], { label: "保存", submit: async form => {
    const tags = new Set(form.get("tags").split(/[,，]/).filter(Boolean));
    if (form.has("keep_empty")) tags.add("");
    if (tags.size === expected.length && expected.every(tag => tags.has(tag))) return;
    const id = container.container_id, saves = target.tagSaves, save = Symbol();
    saves.set(id, save);
    await update(app, "patch", { id, patch: { tags: [...tags], expected_tags: expected } }, ({ container: saved }) => {
      if (app.state.view !== "files") return false;
      const tag = $("filters").elements.tag.value;
      if (saves.get(id) === save) app.updateFileTags(saved, !tag || saved.tags.includes(tag));
      return showsFileFolders(app, container.folder, saved.folder);
    }).finally(() => {
      if (saves.get(id) === save) saves.delete(id);
    });
  } });
}

export function recycleFile(app, { container_id: id, folder, name, latest_version }, button) {
  const expected_path = remotePath(folder, name);
  dialog("移入回收站", [create("p", `「${expected_path}」（v${latest_version}）将移入回收站，可从回收站还原。`)], {
    label: "移入回收站", danger: true, submit: () => confirmedInBackground(app, button, "移入回收站", expected_path, async () => {
      const affectsView = () => app.state.view !== "files" || showsFileFolders(app, folder);
      if (!await update(app, "recycle", { id, expected_path, expected_version: latest_version }, affectsView, affectsView)) return;
      if (app.state.selectedFile?.container_id === id) app.closeDetail();
      show("已移入回收站。");
    }),
  });
}

export function restoreEntry(app, entry, bundle) {
  dialog("还原文件", pathFields(entry.container.name, "", "目标目录"), { label: "还原", submit: async form => {
    const name = form.get("name");
    if (bundle && !isZipName(name)) throw new Error("目录包名称须以 .zip 结尾");
    const patch = { name, folder: form.get("folder") };
    if (await update(app, "restore", { id: entry.recycle.recycle_id, patch })) show("文件已还原。");
  } });
}

export function submitCurrentDirectory(app) {
  const { folder, workspaceBundle } = app.state;
  if (!workspaceBundle) return submitDirectory(app, folder);
  dialog("提交目录包", [create("p", workspaceBundle.root)], {
    label: "提交", submit: (_form, isOpen) => submitLocal(app, workspaceBundle.root, workspaceBundle.container_id, isOpen),
  });
}

export async function submitDirectory(app, directory) {
  const origin = target;
  const version = getDialogVersion();
  const result = await update(app, "commit_directory", { directory });
  if (!result) return;
  const summary = [];
  if (result.committed) summary.push("已提交 " + result.committed + " 项");
  if (result.created_folders) summary.push("已创建 " + result.created_folders + " 个空文件夹");
  if (result.issues.length) summary.push(result.issues.length + " 项待处理");
  if (result.remaining) summary.push(result.remaining + " 项尚未尝试");
  const message = (summary.join("，") || "没有待提交的变更") + "。";
  const details = result.issues.map(({ path, reason, conflict: expected_container }) => {
    const item = create("div");
    item.append(create("p", path, "path"), create("p", reason, "meta"));
    if (expected_container) item.append(action("处理冲突", () => conflict(app, { path, expected_container }, reason)));
    return item;
  });
  for (const path of result.bundle_warnings) details.push(create("p", `已忽略 ${path} 中的 .zxsignore。`, "meta"));
  if (result.symlink_warnings.length) details.push(create("p", `已跳过符号链接 ${result.symlink_warnings.join("、")}。`, "meta"));
  if (details.length && canReportDialog(version)) dialog("目录提交结果", [create("p", message), ...details], { dismiss: "关闭" });
  else show(message);
  return recoverAfterReport(result, origin);
}

export async function initBundle(app) {
  const { folder } = app.state;
  const origin = target;
  const { path } = await api("init_bundle", { path: folder });
  if (target !== origin || app.state.view !== "workspace") return;
  const current = app.state.folder;
  await (current === folder || current.startsWith(folder + "/")
    ? app.select("workspace", path + current.slice(folder.length), null, { preserveSearch: true })
    : app.load(false, null));
  if (target === origin) show("已创建 .zxsignore。");
}

export function submitLocal(app, path, expectedContainer = null, isOpen) {
  return commit(app, { path, expected_container: expectedContainer, choice: "stop" }, isOpen);
}

async function commit(app, request, isOpen) {
  const origin = { target, dialog: getDialogVersion() };
  try {
    const result = await update(app, "commit", request, receipt => {
      const { view, folder } = app.state;
      if (view === "workspace") return true;
      if (view !== "files" || receipt?.outcome !== "committed") return false;
      const destination = receipt.data.container.folder;
      return showsFileFolders(app, destination) || destination.startsWith(remotePath(folder, ""));
    });
    if (!result) return;
    if (result.outcome === "pulled") {
      show("已检出远端最新版到 " + result.data.local + (result.data.backup ? "，本地备份位于 " + result.data.backup : ""));
    } else {
      const target = result.data.container;
      const path = request.choice === "stop" ? "" : " 到 " + remotePath(target.folder, target.name);
      const links = result.data.symlink_warnings;
      const warnings = links?.length ? "已跳过符号链接 " + links.join("、") + "。" : "";
      show("已提交 v" + result.data.version.version + path + "。" + warnings);
    }
  } catch (error) {
    if (origin.target !== target) return;
    if (error.code !== "commit_conflict" || !["stop", "append"].includes(request.choice) || isOpen?.() === false) throw error;
    if (request.choice === "append" && origin.dialog !== getDialogVersion()) throw error;
    if (canReportDialog(origin.dialog)) {
      conflict(app, { ...request, expected_container: error.expected_container }, error.message);
    }
  }
}

function conflict(app, request, message) {
  const controls = create("fieldset", null, "actions conflict-actions");
  const finish = choice => busy(controls, async () => {
    await commit(app, { ...request, choice });
    close();
  }, true);
  const saveNew = () => dialog("另存为新文件", [
    field("name", "新文件名", { required: true }),
  ], { label: "另存", submit: form => commit(app, {
    ...request, choice: "new", name: form.get("name"),
  }) });
  controls.append(
    action("追加到最新版", () => finish("append"), { variant: "ghost primary", inDialog: true }),
    action("另存为新文件", saveNew),
    action("备份本地后拉取", () => finish("pull"), { inDialog: true }),
  );
  const close = dialog("提交冲突", [controls], { warning: message + "。选择追加、另存或备份后拉取。" });
}
