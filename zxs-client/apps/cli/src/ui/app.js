import { api, connect, editTags, getTarget, initBundle, onSessionRejected, selectWorkspace, post, purge, recoverAfterReport, setTarget, submitCurrentDirectory, switchAccount } from "./api.js";
import { empty, renderDetail, renderList, renderListFooter, renderView } from "./view.js";
import { $, action, busy, create, dismissDialog, getDialogVersion, icon, report, resetBusy, show } from "./widgets.js";

const state = {
  view: "files", folder: "/", cursor: null, selectedFile: null, server: null, workspace: "",
  workspaceName: null, workspaceBundle: undefined, bundleWarnings: [], search: false,
  listRequest: 0, detailRequest: 0, checkoutRequest: 0, sessionRequest: 0,
};
const app = { state, select, setConnection, load, loadAfterFolderChange, detail, closeDetail, dropFileRow };
const shell = document.querySelector(".shell");
let filterTimer;
let folderChangeRefresh;
let browseVersion = 0;

function setConnection(info, recovering = false) {
  const changed = setTarget(info.target, recovering && !info.server && info.workspace === state.workspace);
  if (changed) {
    state.bundleWarnings = [];
    resetBusy($("refresh"), $("next"), $("sync"), $("submit-local"), $("init-bundle"));
  }
  state.server = info.server;
  state.workspace = info.workspace;
  state.workspaceName = info.workspace_name;
  const server = $("server");
  server.textContent = info.server || "尚未连接";
  server.title = server.textContent;
  $("signal").classList.toggle("online", Boolean(info.server));
  const account = $("account");
  account.replaceChildren(icon(info.server ? "disconnect" : "connect"));
  account.title = info.server ? "断开连接" : "连接服务器";
  account.setAttribute("aria-label", account.title);
  renderFileActions();
  renderPath();
  return changed;
}

function renderPath() {
  const bar = $("crumbs");
  bar.replaceChildren();
  const view = state.view;
  if (view !== "workspace" && view !== "files") return;
  const local = view === "workspace";
  const current = state.folder;
  const add = (text, path, title = text) => {
    const node = action(text, () => select(view, path), { variant: "ghost crumb" });
    node.replaceChildren(create("span", text, "ellipsis"));
    node.title = title;
    if (path === current) node.setAttribute("aria-current", "location");
    bar.append(node);
  };
  add(local ? state.workspaceName || "根目录" : "根目录", local ? "." : "/", local ? state.workspace || "根目录" : "根目录");
  let path = "";
  for (const part of current.split("/").filter(part => part && part !== ".")) {
    path += "/" + part;
    bar.append(icon("chevron"));
    add(part, local ? path.slice(1) : path);
  }
}

function select(view, folder, version, { preserveSearch = false } = {}) {
  retireBrowse();
  state.view = view;
  state.folder = folder ?? (view === "workspace" ? "." : "/");
  // Wait for the selected directory to be identified before offering either submission mode.
  state.workspaceBundle = undefined;
  if (!preserveSearch) $("filters").reset();
  state.search = false;
  $("purge-all").hidden = true;
  $("rows").replaceChildren();
  closeDetail();
  $("count").textContent = "";
  $("empty").hidden = true;
  document.querySelector(".workspace").scrollTop = 0;
  renderView(view);
  renderPath();
  return load(false, version);
}

function loadAfterFolderChange() {
  if (!$("table").hasAttribute("aria-busy")) return load(false, null);
  folderChangeRefresh = state.listRequest;
}

async function load(append = false, version = getDialogVersion(), { background = false, onMissingFolder } = {}) {
  const cursor = append ? state.cursor : null;
  if ((append && !cursor) || (background && $("table").hasAttribute("aria-busy"))) return;
  if (!append && !background) {
    clearTimeout(filterTimer);
    resetPagination();
  }
  const id = ++state.listRequest;
  const detailRequest = state.detailRequest;
  const current = () => id === state.listRequest && (!background || detailRequest === state.detailRequest);
  if (state.view !== "workspace" && !state.server) {
    $("table").removeAttribute("aria-busy");
    return empty("连接 zxs-s 服务器后即可查看文件。", "connect");
  }
  const q = $("search").value.trim() || null;
  const tag = state.view === "files" ? $("filters").elements.tag.value || null : null;
  $("table").setAttribute("aria-busy", "true");
  try {
    const page = await loadView(state.view, state.folder, cursor, q, tag);
    if (!current()) return;
    state.search = Boolean(q || tag);
    state.workspaceBundle = state.view === "workspace" && page.mode === "bundle" ? page : null;
    if (state.view === "workspace" && page.mode === "changes") updateBundleWarnings(page.bundle_warnings);
    state.cursor = state.view === "workspace" ? null : page.next_cursor;
    renderList(app, page, append);
    $("purge-all").hidden = state.view !== "recycle" || !$("rows").rows.length;
    const containers = detailRequest === state.detailRequest ? page.containers : undefined;
    const selected = containers?.find(item => item.container_id === state.selectedFile?.container_id);
    if (state.selectedFile && !fileRow(state.selectedFile.container_id)) closeDetail();
    else if (selected && selected.latest_version !== state.selectedFile.latest_version) {
      closeDetail(false, selected);
      await detail(selected.container_id, false, true, version, { background });
    } else renderSelection(selected);
    return true;
  } catch (error) {
    if (!current() || error.status === 401) return;
    if (version !== null) report(error.message, version);
    const invalidFolder = error.status === 404 || (error.code === "remote_conflict" && !append && !q && !tag);
    if (invalidFolder && state.view === "files" && state.folder !== "/") {
      if (error.status === 404) onMissingFolder?.(state.folder);
      return select("files", undefined, version);
    }
  } finally {
    const folderChanged = folderChangeRefresh === id;
    if (folderChanged) folderChangeRefresh = undefined;
    if (id === state.listRequest) {
      $("table").removeAttribute("aria-busy");
      if (folderChanged) void load(false, null);
    }
  }
}

function updateBundleWarnings(warnings) {
  const key = path => path.toLowerCase().normalize("NFC");
  const folder = key(state.folder);
  const prefix = folder === "." ? "" : folder + "/";
  const current = new Set(warnings.map(key));
  state.bundleWarnings = state.bundleWarnings.filter(warning => {
    const path = key(warning);
    const parent = path.slice(0, path.lastIndexOf("/") + 1);
    return current.has(path) || (path !== folder && parent !== prefix);
  });
}

async function recoverConnection(current) {
  const dialog = $("form-dialog");
  if (dialog.open) {
    dialog.addEventListener("close", () => current() && recoverConnection(current), { once: true });
    return;
  }
  const { server, workspace } = state;
  const request = ++state.sessionRequest;
  const session = await api("session").catch(() => null);
  if (request !== state.sessionRequest || !current() || !session || !setConnection(session, true)) {
    return;
  }
  const recovered = getTarget();
  await (state.view === "workspace" && session.workspace === workspace ? load() : select(state.view));
  if (!session.server && recovered === getTarget() && !dialog.open) {
    connect(app, server);
  }
}

async function refresh(checkSession = true, version = getDialogVersion(), options) {
  const target = getTarget();
  const browse = browseVersion;
  const request = checkSession ? ++state.sessionRequest : null;
  const session = checkSession ? await api("session") : null;
  if (target !== getTarget() || (request !== null && request !== state.sessionRequest)) return;
  if (browse !== browseVersion && session?.target === target?.key) return;
  const { view, workspace, folder, selectedFile, detailRequest } = state;
  if (session && setConnection(session)) return select(view, view === "workspace" && session.workspace === workspace ? folder : undefined);
  if (await load(false, version, options) && selectedFile && detailRequest === state.detailRequest &&
      !$("details").querySelector("button[aria-busy=true]")) {
    await detail(selectedFile.container_id, false, false, version);
  }
}

function browseBusy(node, job) {
  const target = getTarget();
  const browse = browseVersion;
  return busy(node, job, false, () => getTarget() === target && browse === browseVersion);
}

function workspaceBusy(node, job) {
  const target = getTarget();
  return busy(node, job, false, () => getTarget() === target);
}

function retireBrowse() {
  ++browseVersion;
  resetBusy($("refresh"), $("next"));
}

function resetPagination() {
  state.cursor = null;
  $("next").hidden = true;
}

function renderFileActions() {
  const files = state.view === "files";
  const inDisk = files && state.folder !== "/" && !state.search;
  const workspace = state.view === "workspace";
  const searchingWorkspace = workspace && (state.search || Boolean($("search").value.trim()));
  const sync = $("sync");
  sync.hidden = !state.server || !(workspace || inDisk);
  sync.querySelector("span").textContent = workspace ? "同步已追踪" : "同步此目录";
  $("workspace-tools").hidden = !workspace;
  const folderReady = state.server && state.workspaceBundle !== undefined && !searchingWorkspace;
  const submit = $("submit-local");
  submit.hidden = !folderReady || state.folder === ".";
  submit.querySelector("span").textContent = state.workspaceBundle ? "提交目录包" : "提交当前目录";
  $("init-bundle").hidden = !folderReady || !state.folder.includes("/") || Boolean(state.workspaceBundle);
  const tags = $("edit-tags");
  tags.hidden = !state.server || !files;
  tags.disabled = !state.selectedFile;
  tags.title = state.selectedFile ? "添加标签" : "选择文件后添加标签";
}

async function syncLocal() {
  const origin = { target: getTarget(), dialog: getDialogVersion() };
  const folder = state.view === "files" ? state.folder : null;
  const result = await api("sync", { folder }).catch(error => {
    if (origin.target === getTarget()) {
      throw error;
    }
  });
  if (!result || origin.target !== getTarget()) return;
  state.bundleWarnings = result.bundle_warnings;
  let emptyResult = folder ? "目录已同步" : "没有需要同步的项目";
  if (!result.password_rejected && !result.inventory_incomplete) {
    // Keep the completed sync result when its follow-up refresh fails.
    await refresh(false, null, { onMissingFolder: path => {
      if (path === folder) emptyResult = "同步已完成，原目录已不可用";
    } }).catch(() => {});
  }
  if (origin.target !== getTarget()) return;
  const counts = [];
  if (result.updated) counts.push("已同步 " + result.updated + " 项到本地工作区");
  if (result.local_changes) counts.push("已保留 " + result.local_changes + " 项本地修改");
  if (result.remote_missing.length) counts.push(result.remote_missing.length + " 项远端不可用");
  if (result.issues.length) {
    report([...counts, ...result.issues.map(issue => issue.path + " — " + issue.reason)].join("\n"), origin.dialog);
    return recoverAfterReport(result, origin.target);
  }
  show((counts.join("，") || emptyResult) + "。");
}

function loadView(view, folder, cursor, q, tag) {
  if (view === "workspace") {
    return q ? api("search_workspace", { query: q }) : api("browse_workspace", { directory: folder });
  }
  if (view === "recycle") return api("recycle_list", { filter: { cursor, limit: 100 } });
  return api("list", { filter: {
    folder: q || tag ? null : folder, cursor, limit: 100, q, tag,
  } });
}

async function detail(id, focus = false, fromList = false, version = getDialogVersion(), { background = false } = {}) {
  if (state.selectedFile && state.selectedFile.container_id !== id) closeDetail();
  const request = ++state.detailRequest;
  const currentRow = () => request === state.detailRequest && state.view === "files" ? fileRow(id) : undefined;
  const data = await api("detail", { id }, getTarget(), { recoverAfterCurrentDialog: background }).catch(error => {
    if (error.status !== 404 && currentRow()) throw error;
  });
  const title = currentRow()?.querySelector(".file-link").title;
  if (!title) return;
  if (!data || (state.search ? title : `${state.folder}/${title}`) !== `${data.container.folder}/${data.container.name}`) {
    closeDetail();
    return fromList ? undefined : load(false, version, { background });
  }
  renderDetail(app, data);
  renderSelection(data.container);
  if (focus) $("details").focus({ preventScroll: true });
}

function closeDetail(restoreFocus = false, selection = null) {
  const id = state.selectedFile?.container_id;
  ++state.detailRequest;
  $("details").hidden = true;
  $("detail-content").replaceChildren();
  renderSelection(selection);
  if (restoreFocus && id) fileRow(id)?.querySelector(".file-link").focus({ preventScroll: true });
}

function dropFileRow(id) {
  fileRow(id)?.remove();
  if (state.selectedFile?.container_id === id) closeDetail();
  renderListFooter(state);
}

const fileRow = id => Array.from($("rows").rows).find(row => row.dataset.rowKey === id);

function renderSelection(container = state.selectedFile) {
  state.selectedFile = container;
  if (container) $("details").setAttribute("aria-label", container.name);
  renderFileActions();
  const id = container?.container_id;
  for (const row of $("rows").rows) {
    const current = row.dataset.rowKey === id;
    row.dataset.selected = current;
    const link = row.querySelector(".file-link");
    if (current) link.setAttribute("aria-current", "true");
    else link.removeAttribute("aria-current");
  }
}

function moveFocus(event) {
  const buttons = Array.from($("rows").querySelectorAll(".file-link"));
  if (!buttons.length) return;
  event.preventDefault();
  const focused = buttons.indexOf(document.activeElement);
  const current = focused >= 0 ? focused : buttons.findIndex(node => node.getAttribute("aria-current") === "true");
  const step = event.key === "ArrowDown" ? 1 : -1;
  const index = current < 0 ? (step > 0 ? 0 : buttons.length - 1)
    : Math.max(0, Math.min(buttons.length - 1, current + step));
  buttons[index].focus();
  buttons[index].scrollIntoView({ block: "nearest" });
}

function listKeys(event) {
  if (event.isComposing || shell.inert || $("form-dialog").open || event.altKey || event.metaKey || event.ctrlKey) return;
  const inField = event.target instanceof Element && event.target.closest("input, textarea, select, [contenteditable]");
  if (event.key === "Escape") {
    if (state.selectedFile) { event.preventDefault(); closeDetail(true); return; }
    if (state.view !== "recycle" && ($("search").value || $("filters").elements.tag.value)) {
      event.preventDefault();
      $("filters").reset();
      retireBrowse();
      load();
    }
    return;
  }
  if (inField) return;
  if (event.key === "/") {
    event.preventDefault();
    if (state.view === "recycle") select("files");
    $("search").focus();
  } else if (event.key === "Backspace" && state.view !== "recycle") {
    const root = state.view === "workspace" ? "." : "/";
    if (state.folder === root) return;
    const slash = state.folder.lastIndexOf("/");
    event.preventDefault();
    select(state.view, slash > 0 ? state.folder.slice(0, slash) : root);
  } else if (["ArrowUp", "ArrowDown"].includes(event.key) && !$("details").contains(event.target)) {
    moveFocus(event);
  }
}

for (const node of document.querySelectorAll("[data-icon]")) node.prepend(icon(node.dataset.icon));
for (const nav of document.querySelectorAll("button[data-view]")) nav.addEventListener("click", () => select(nav.dataset.view));
$("filters").addEventListener("submit", event => {
  event.preventDefault();
  retireBrowse();
  load();
});
$("filters").addEventListener("input", () => {
  retireBrowse();
  ++state.listRequest;
  resetPagination();
  if (state.view === "workspace") renderFileActions();
  clearTimeout(filterTimer);
  filterTimer = setTimeout(() => { if (state.view !== "recycle") load(); }, 180);
});
$("refresh").addEventListener("click", event => browseBusy(event.currentTarget, refresh));
$("sync").addEventListener("click", event => workspaceBusy(event.currentTarget, syncLocal));
$("next").addEventListener("click", event => browseBusy(event.currentTarget, () => load(true)));
$("close-detail").addEventListener("click", () => closeDetail(true));
$("dialog-close").addEventListener("click", dismissDialog);
$("dialog-cancel").addEventListener("click", dismissDialog);
$("form-dialog").addEventListener("keydown", event => {
  if (event.isComposing && (event.key === "Enter" || event.key === "Escape")) event.preventDefault();
});
$("form-dialog").addEventListener("cancel", event => { event.preventDefault(); dismissDialog(); });
$("submit-local").addEventListener("click", event => workspaceBusy(event.currentTarget, () => submitCurrentDirectory(app)));
$("workspace-location").addEventListener("click", () => selectWorkspace(app));
$("init-bundle").addEventListener("click", event => workspaceBusy(event.currentTarget, () => initBundle(app)));
$("edit-tags").addEventListener("click", () => editTags(app, state.selectedFile));
$("purge-all").addEventListener("click", () => purge(app));
$("account").addEventListener("click", () => switchAccount(app));
document.addEventListener("keydown", listKeys);

onSessionRejected(recoverConnection);
renderView(state.view);
renderPath();
try {
  const secret = location.hash.slice(1);
  if (secret) {
    try {
      await post("/access", { token: secret });
    } catch (error) {
      if (error.status !== 401) throw error;
    }
    history.replaceState(null, "", "/");
  }
  setConnection(await api("session"));
  shell.inert = false;
  if (!state.server) connect(app);
  await load();
} catch (error) {
  shell.inert = false;
  report(error.message);
}
