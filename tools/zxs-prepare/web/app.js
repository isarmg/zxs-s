import { api, hasAccess } from "./api.js";

const $ = id => document.getElementById(id);
const isWindows = navigator.userAgent.includes("Windows");
const dialog = $("confirm");
const dataDisk = document.querySelector('[value="data"]');

let disk;
let within = "";
let busy = false;
let rootRevision = 0;
let confirmation;
const bundles = new Set();

function diskPath(path) {
  return isWindows ? path.replace(/^"(.*)"$/, "$1") : path;
}

function element(tag, text, className) {
  const node = document.createElement(tag);
  node.textContent = text;
  if (className) node.className = className;
  return node;
}

function button(text, click, className) {
  const node = element("button", text, className);
  node.type = "button";
  node.addEventListener("click", click);
  return node;
}

function notice(message, error = false) {
  $("notice").textContent = message;
  $("notice").dataset.error = String(error);
  $("notice").hidden = !message;
}

async function run(job) {
  if (busy) return;
  const revision = rootRevision;
  const previous = disk;
  setBusy(true);
  try {
    await job(revision);
  } catch (error) {
    if (revision === rootRevision) notice(error.message, true);
  } finally {
    setBusy(false);
    if (disk !== previous) render();
  }
}

function setBusy(value) {
  busy = value;
  $("root").disabled = value;
  $("read").disabled = value;
  $("workspace").inert = value;
  $("workspace").setAttribute("aria-busy", String(value));
  $("prune-panel").inert = value;
}

async function open(root, path, revision) {
  const scanned = await api({ action: "scan", root, within: path });
  if (revision === rootRevision) {
    const nextDirectory = scanned.status === "data" ? path : "";
    if (disk?.root !== scanned.root || within !== nextDirectory) {
      $("table-scroll").scrollTop = 0;
    }
    disk = scanned;
    within = nextDirectory;
    if (scanned.status !== "data") bundles.clear();
  }
}

async function recover(root, path, revision) {
  for (const directory of path ? [path, ""] : [""]) {
    if (revision !== rootRevision) return;
    try {
      await open(root, directory, revision);
      return;
    } catch {
      // A nested directory may have disappeared during the attempted preparation.
    }
  }
  if (revision === rootRevision) disk = undefined;
}

function navigate(path) {
  run(async revision => {
    notice("");
    await open(disk.root, path, revision);
  });
}

function renderPath() {
  const nav = $("breadcrumbs");
  nav.replaceChildren(button("盘根", () => navigate("")));
  let path = "";
  if (!within) return;
  for (const part of within.split("/")) {
    path = path ? path + "/" + part : part;
    const parent = path;
    nav.append(element("span", "/", "crumb"));
    if (path === within) nav.append(element("span", part, "crumb"));
    else nav.append(button(part, () => navigate(parent)));
  }
}

function size(bytes) {
  for (const [factor, unit] of [[1073741824, "GiB"], [1048576, "MiB"], [1024, "KiB"]]) {
    if (bytes >= factor) return (bytes / factor).toFixed(1) + " " + unit;
  }
  return bytes + " B";
}

function setBundle(path, packed) {
  if (packed) {
    for (const child of bundles) {
      if (child.startsWith(path + "/")) bundles.delete(child);
    }
    bundles.add(path);
  } else {
    bundles.delete(path);
  }
}

function row(entry) {
  const tr = document.createElement("tr");
  const isDirectory = entry.kind === "directory";
  const packed = bundles.has(entry.path);
  const name = element("td", "");
  const label = isDirectory
    ? button(entry.name, () => navigate(entry.path), "file-name")
    : element("span", entry.name, "item-name");
  if (isDirectory) label.disabled = packed;
  const line = element("div", "", "item-line");
  const entryIcon = isDirectory ? ".directory" : ".file";
  const mark = selected => $("entry-icons").content.querySelector(selected ? ".bundle" : entryIcon).cloneNode(true);
  line.append(mark(packed), label);
  name.append(line);
  const choice = element("td", "");
  if (entry.bundle_error) {
    choice.textContent = entry.bundle_error;
  } else {
    const select = document.createElement("select");
    select.setAttribute("aria-label", entry.name + " 的处理方式");
    select.add(new Option(isDirectory ? "保留层级" : "单文件容器", "default"));
    select.add(new Option("ZIP 目录包", "bundle"));
    select.value = packed ? "bundle" : "default";
    select.addEventListener("change", () => {
      const selected = select.value === "bundle";
      setBundle(entry.path, selected);
      line.firstElementChild.replaceWith(mark(selected));
      if (isDirectory) label.disabled = selected;
      renderPlan();
    });
    choice.append(select);
  }
  tr.append(name, element("td", entry.kind === "file" ? size(entry.bytes) : ""), choice);
  return tr;
}

function renderPlan() {
  $("plan-title").textContent = disk.status === "pending" ? "完成准备" : "准备方式";
  $("kind").hidden = disk.status === "pending" || disk.status === "prepared";
  $("recycle").disabled = disk.status !== "empty";
  if ($("recycle").disabled) dataDisk.checked = true;
  $("backup").hidden = disk.status !== "data";
  $("mount").hidden = disk.status !== "data";
  $("mount-name").required = disk.status === "data" && disk.mount_name === null;
  $("mount-name").placeholder = disk.mount_name ?? "填写数据根下的一级目录名";
  $("bundles").hidden = !bundles.size || disk.status !== "data";
  const selection = document.createDocumentFragment();
  for (const path of Array.from(bundles).sort()) {
    const li = element("li", path);
    const remove = button("移除", () => {
      bundles.delete(path);
      render();
    }, "remove");
    remove.setAttribute("aria-label", "移除 ZIP 选择 " + path);
    li.append(remove);
    selection.append(li);
  }
  $("selection").replaceChildren(selection);
  $("prepare").hidden = disk.status === "prepared";
  $("prepare").textContent = disk.status === "pending" ? "继续准备" : "准备磁盘";
}

function render() {
  $("workspace").hidden = !disk;
  if (!disk) return;
  renderPath();
  $("breadcrumbs").hidden = disk.status === "prepared" || disk.status === "pending";
  const rows = document.createDocumentFragment();
  for (const entry of disk.entries) rows.append(row(entry));
  $("rows").replaceChildren(rows);
  $("table-scroll").hidden = !disk.entries.length;
  $("empty").hidden = disk.entries.length > 0;
  $("empty").textContent = ({
    prepared: "此盘已准备。",
    pending: "发现未完成的目录切换。",
  })[disk.status] || "此目录为空。";
  renderPlan();
}

function clearDisk() {
  rootRevision += 1;
  disk = undefined;
  within = "";
  $("workspace").hidden = true;
  bundles.clear();
  dataDisk.checked = true;
  $("mount-name").value = "";
  confirmation = undefined;
  if (dialog.open) dialog.close();
  notice("");
}

$("root").addEventListener("input", clearDisk);

$("read-form").addEventListener("submit", event => {
  event.preventDefault();
  if (busy) return;
  const root = diskPath($("root").value);
  clearDisk();
  run(revision => open(root, "", revision));
});

function prepareRequest() {
  const root = disk.root;
  if (disk.status === "pending") return { action: "resume", root };
  if (disk.status === "empty") {
    return { action: "init", root, kind: $("recycle").checked ? "recycle" : "data" };
  }
  return {
    action: "prepare", root, mount_name: $("mount-name").value || disk.mount_name, bundle: Array.from(bundles)
  };
}

$("prepare").addEventListener("click", () => {
  if (busy || !disk || disk.status === "prepared" || dialog.open) return;
  if (disk.status === "data" && !$("mount-name").reportValidity()) return;
  const request = prepareRequest();
  confirmation = { disk, request, within };
  $("confirm-title").textContent = request.action === "resume" ? "继续准备" : "准备磁盘";
  $("confirm-root").textContent = request.root;
  if (request.action === "prepare") {
    $("confirm-detail").textContent = "将原地发布数据盘。服务端挂载名为「" + request.mount_name + "」。"
      + "原件会保存在盘内 .zxs/originals/。选择的 ZIP 共 " + request.bundle.length + " 项。";
  } else if (request.action === "resume") {
    $("confirm-detail").textContent = "按盘上的记录完成剩余切换。";
  } else {
    $("confirm-detail").textContent =
      "为此空目录写入" + (request.kind === "recycle" ? "回收盘" : "数据盘") + "身份。";
  }
  dialog.showModal();
});

dialog.addEventListener("cancel", () => { confirmation = undefined; });
dialog.addEventListener("submit", event => {
  event.preventDefault();
  if (!dialog.open) return;
  const plan = confirmation;
  confirmation = undefined;
  dialog.close();
  if (event.submitter?.value !== "start" || !plan || plan.disk !== disk) return;
  run(async revision => {
    notice("正在准备磁盘…");
    let result;
    try {
      result = await api(plan.request);
    } catch (error) {
      await recover(plan.request.root, plan.within, revision);
      throw error;
    }
    if (revision !== rootRevision) return;
    disk = { ...disk, root: result.root, status: "prepared", entries: [] };
    within = "";
    bundles.clear();
    const count = result.containers + " 个文件容器。";
    notice("磁盘已准备。" + (result.originals ? count + " 原件保存在 " + result.originals : ""));
  });
});

const historyForm = $("history-form");
const pruneForm = $("prune-form");
const pruneDialog = $("prune-confirm");
const versionSelect = pruneForm.elements.retain_from;
let inspection;
let pruneRequest;

function clearHistorySelection() {
  inspection = undefined;
  pruneRequest = undefined;
  pruneForm.hidden = true;
  if (pruneDialog.open) pruneDialog.close();
}

historyForm.addEventListener("input", clearHistorySelection);
historyForm.addEventListener("submit", event => {
  event.preventDefault();
  const target = {
    disk: diskPath(historyForm.elements.disk.value),
    container: historyForm.elements.container.value,
  };
  run(async () => {
    notice("");
    clearHistorySelection();
    inspection = target;
    let expected;
    try {
      expected = await api({ action: "version_history", ...target });
    } catch (error) {
      if (inspection !== target) return;
      clearHistorySelection();
      throw error;
    }
    if (inspection !== target) return;
    inspection = { ...target, expected };
    pruneForm.reset();
    const options = document.createDocumentFragment();
    for (const version of expected.versions) options.append(new Option(`v${version}`, version));
    versionSelect.replaceChildren(options);
    pruneForm.hidden = false;
  });
});
pruneForm.addEventListener("submit", event => {
  event.preventDefault();
  if (busy || !inspection?.expected || pruneDialog.open) return;
  const retain_from = Number(versionSelect.value);
  const renumber = pruneForm.elements.renumber.checked;
  const count = inspection.expected.versions.indexOf(retain_from);
  pruneRequest = { action: "prune", ...inspection, retain_from, renumber };
  $("prune-target").textContent = `${inspection.disk} · ${inspection.container}`;
  $("prune-detail").textContent = `永久删除 ${count} 个旧版本，保留从 v${retain_from} 开始的版本。`
    + (renumber ? " 编号改变时会生成新的容器 ID。" : "");
  pruneDialog.showModal();
});
pruneDialog.addEventListener("cancel", () => { pruneRequest = undefined; });
pruneDialog.addEventListener("submit", event => {
  event.preventDefault();
  if (!pruneDialog.open) return;
  const request = pruneRequest;
  pruneRequest = undefined;
  pruneDialog.close();
  if (event.submitter?.value !== "prune" || !request) return;
  run(async () => {
    clearHistorySelection();
    notice("正在裁剪历史版本…");
    const result = await api(request);
    notice(`已裁剪 ${result.removed.length} 个旧版本，保留 ${result.retained.length} 个。`
      + (result.container_id ? ` 新容器 ID 为 ${result.container_id}。` : "")
      + (result.cleanup_pending ? ` 暂存清理延后，位置为 ${result.cleanup_pending}。` : ""));
  });
});

$("root").placeholder = isWindows ? "D:\\zxs-s"
  : navigator.userAgent.includes("Macintosh") ? "/Volumes/disk1" : "/mnt/disk1";
historyForm.elements.disk.placeholder = $("root").placeholder;
if (!hasAccess) notice("请使用终端显示的本机链接。", true);
render();
