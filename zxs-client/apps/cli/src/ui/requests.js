import { $, busy, canReportDialog, closeDialog, create, dialog, field, getDialogVersion, show } from "./widgets.js";
import { withTransfer } from "./progress.js";

export let target;
let recoverSession;

// A receipt may survive automatic recovery. New requests and edits must still belong to the original target.
export function snapshot(state = {}) {
  const start = target, dialog = getDialogVersion();
  const { browseVersion, selectionVersion, detailRequest } = state;
  const current = () => start === target;
  return {
    target: start, dialog, selectionVersion, detailRequest, current,
    sameView: () => current() && browseVersion === state.browseVersion,
    sameDialog: () => current() && dialog === getDialogVersion(),
    canReport: (visible = true) => current() ? visible : target?.recoveredFrom === start,
  };
}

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
  const response = await fetch(route, { method: "POST", headers, body: JSON.stringify(data) });
  const result = await response.json();
  if (!response.ok) {
    const { message, code, reason, expected_container } = result;
    throw Object.assign(new Error(message || "操作失败"), { code, reason, expected_container, status: response.status });
  }
  return result;
}

const transferLabels = {
  checkout: "检出", commit: "提交", commit_directory: "提交目录", sync: "同步",
  restore: "还原", move_file: "更新文件",
};
export function api(action, args = {}, expectedTarget = target, { recoverAfterCurrentDialog = false } = {}) {
  const label = transferLabels[action];
  const version = getDialogVersion();
  const send = id => post("/api", { action, ...args }, id, expectedTarget?.key);
  return (label ? withTransfer(label, send, action !== "restore" && action !== "move_file") : send(null)).catch(async error => {
    const recoveryDialog = recoverAfterCurrentDialog ? getDialogVersion() : version;
    const current = () => expectedTarget === target && canReportDialog(recoveryDialog);
    if (error.status === 401 && action !== "login" && action !== "session" && current()) await recoverSession(current);
    throw error;
  });
}

export async function update(app, action, args, { origin = snapshot(), refresh = () => true, missing = () => true } = {}) {
  const recoverAfterCurrentDialog = action === "recycle" || action === "move_folder" || args.recursive;
  const result = await api(action, args, origin.target, { recoverAfterCurrentDialog }).catch(async error => {
    if (origin.current() && error.status === 404 && missing() &&
        ((app.state.view === "files" && ["move_file", "edit_tags", "recycle", "move_folder", "delete_folder"].includes(action)) ||
         (app.state.view === "recycle" && args.id && ["restore", "purge"].includes(action)) ||
         (app.state.view === "workspace" && ["checkout", "commit", "sync_delete"].includes(action)))) {
      await app.load(false, null);
    }
    if (origin.current()) throw error;
  });
  if (!origin.current()) return;
  if (!result?.password_rejected && (action !== "checkout" || app.state.view === "workspace") && refresh(result)) {
    const waitForCurrentList = action === "checkout" || action === "commit_directory" ||
      (action === "move_folder" && app.state.view === "files");
    await (waitForCurrentList ? app.reloadAfterCurrentList() : app.load(false, null));
  }
  return origin.canReport() ? result : undefined;
}

export function recoverAfterReport(result, origin = target) {
  if (!result?.password_rejected) return;
  const reportVersion = getDialogVersion();
  return recoverSession(() => origin === target && canReportDialog(reportVersion));
}

export function confirmedInBackground(app, button, label, path, run) {
  closeDialog();
  const origin = snapshot(app.state);
  const here = () => origin.sameView() && origin.sameDialog() && origin.selectionVersion === app.state.selectionVersion;
  return busy(button, async () => {
    try { await withTransfer(label + " · " + path, () => run(here), false); }
    catch (error) {
      if (!origin.current()) return;
      if (here()) dialog(label + "失败", [create("p", path)], { warning: error.message, dismiss: "关闭" });
      else show(label + "失败 · " + path + "。" + error.message, "error");
    }
  });
}

function sessionDialog(app, action, title, label, fields) {
  dialog(title, fields, { label, submit: async (form, isOpen) => {
    const origin = snapshot(), selecting = action === "select_workspace";
    const session = await api(action, Object.fromEntries(form), origin.target);
    if (!origin.current() || (selecting && session.target === origin.target?.key && !isOpen())) return;
    const { view, workspace, folder } = app.state;
    if (!app.setConnection(session) && !selecting) show("");
    if (selecting) return app.select("workspace");
    return app.select(view, view === "workspace" && session.workspace === workspace ? folder : undefined);
  } });
}

export function selectWorkspace(app) {
  const path = field("path", "工作区目录", { value: app.state.workspace, required: true, spellcheck: false });
  sessionDialog(app, "select_workspace", "选择工作区", "保存", [path]);
}

export function connect(app, server = app.state.server) {
  sessionDialog(app, "login", "连接服务器", "登录", [
    field("server", "服务器地址", { value: server || "http://127.0.0.1:7738", required: true }),
    field("password", "口令", { type: "password", autocomplete: "current-password" }),
  ]);
}

export function switchAccount(app) {
  if (!app.state.server) return connect(app);
  sessionDialog(app, "logout", "断开连接", "断开连接", [create("p", "断开与 " + app.state.server + " 的当前会话。")]);
}
