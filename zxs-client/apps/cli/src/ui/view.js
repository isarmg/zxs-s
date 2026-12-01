import { api, checkout, deleteFolder, edit, getTarget, moveFolder, pruneHistory, purge, recycleFile, restoreEntry, submitDirectory, submitLocal, syncDelete, untrack } from "./api.js";
import { $, action, bytes, create, icon, isZipName, show, time } from "./widgets.js";

const views = {
  files: { empty: ["此处没有文件。", "folder"], columns: [["名称", "name"], ["标签", "tags"], ["版本", "version"], ["更新时间", "time"], ["操作", "action"]] },
  workspace: { empty: ["没有本地变更。", "workspace"], columns: [["名称", "name"], ["版本", "version"], ["状态", "status"], ["操作", "action"]] },
  bundle: { empty: ["此目录为空。", "folder"], columns: [["名称", "name"]] },
  recycle: { empty: ["回收站为空。", "trash"], columns: [["名称", "name"], ["标签", "tags"], ["版本", "version"], ["回收时间", "time"], ["操作", "action"]] },
};

export function renderView(viewName) {
  $("filters").hidden = viewName === "recycle";
  $("tag-filter").hidden = viewName !== "files";
  $("search").placeholder = viewName === "workspace" ? "搜索工作区" : "搜索文件名";
  $("bundle-warning").hidden = true;
  for (const nav of document.querySelectorAll("button[data-view]")) {
    if (nav.dataset.view === viewName) {
      nav.setAttribute("aria-current", "page");
      $("table").setAttribute("aria-label", nav.textContent);
    } else nav.removeAttribute("aria-current");
  }
  renderColumns(viewName);
}

function renderColumns(viewName) {
  $("table").dataset.view = viewName;
  const heading = create("tr");
  const widths = [];
  for (const [label, key] of views[viewName].columns) {
    const th = create("th", label, columnClass(key));
    th.scope = "col";
    heading.append(th);
    widths.push(create("col", null, "col-" + key));
  }
  $("columns").replaceChildren(heading);
  $("table-widths").replaceChildren(...widths);
}

const operationKey = (...parts) => JSON.stringify([getTarget()?.key, ...parts]);
const columnClass = key => `${key}-column meta numeric`;

export function empty(text, glyph) {
  $("empty").replaceChildren(icon(glyph, true), create("p", text));
  $("empty").hidden = false;
}

function fileKind(name) {
  if (isZipName(name)) return "archive";
  if (/\.(mp3|wav|ogg|m4a|aac|flac|mp4|webm|mov|mkv|m4v|jpe?g|png|gif|webp|avif|heic|tiff?)$/i.test(name)) return "media";
  return "file";
}

function containerLabel(container, bundles) {
  return { name: container.name, kind: bundles.includes(container.container_id) ? "bundle" : fileKind(container.name) };
}

function fileIcon(kind) {
  const node = create("span", null, "file-icon");
  node.dataset.kind = kind;
  if (kind === "archive") node.title = "压缩包";
  if (kind === "bundle") node.title = "目录包";
  node.append(icon(kind));
  return node;
}

const versionLabel = number => number ? create("span", "v" + number, "badge") : "";
function tagList(tags) {
  const limit = 2;
  const node = create("div", null, "tag-pills");
  node.title = tags.join(", ");
  for (const tag of tags.slice(0, limit)) node.append(create("span", tag, "badge tag-pill"));
  if (tags.length > limit) node.append(create("span", "+" + (tags.length - limit), "badge tag-more"));
  return node;
}

function row(view, { key, name, kind, subtitle, busyKey, tooltip }, cells, open) {
  const tr = create("tr");
  tr.dataset.rowKey = key;
  const label = action(name, open, { variant: "file-link", busyKey });
  const title = create("span", null, "file-label");
  title.append(create("span", name, "ellipsis"));
  if (subtitle) title.append(create("span", subtitle, "meta ellipsis"));
  label.replaceChildren(fileIcon(kind), title);
  label.title = tooltip ?? (subtitle ? `${subtitle}/${name}` : name);
  label.setAttribute("aria-label", tooltip ?? name);
  tr.addEventListener("click", event => {
    if (!event.target.closest("button")) label.click();
  });
  tr.insertCell().append(label);
  for (const [index, cell] of cells.entries()) {
    const [, field] = views[view].columns[index + 1];
    const td = tr.insertCell();
    td.className = columnClass(field);
    if (typeof cell === "string") {
      const text = create("span", cell, "ellipsis");
      text.title = cell;
      td.append(text);
    } else { td.append(cell); }
  }
  return tr;
}

function fileRows(app, page) {
  const rows = [];
  const disk = app.state.folder === "/";
  for (const { folder } of page.folders) {
    const entry = { key: folder, name: folder.split("/").at(-1), kind: disk ? "disk" : "folder" };
    const actions = create("div", null, "row-actions");
    if (!disk) actions.append(
      action("移动或重命名文件夹", () => moveFolder(app, folder), { glyph: "edit", iconOnly: true }),
      action("删除文件夹", () => deleteFolder(app, folder), { variant: "ghost danger", glyph: "trash", iconOnly: true }),
    );
    rows.push(row("files", entry, ["", "", "", actions], () => app.select("files", folder)));
  }
  for (const c of page.containers) {
    const label = containerLabel(c, page.bundles);
    const subtitle = app.state.search ? c.folder : "";
    const entry = { key: c.container_id, subtitle, ...label };
    const bundle = label.kind === "bundle";
    const actions = create("div", null, "row-actions");
    actions.append(
      action(bundle ? "移动或重命名目录包" : "移动或重命名文件",
        () => edit(app, c, bundle), { glyph: "edit", iconOnly: true }),
      action("移入回收站", () => recycleFile(app, c), { variant: "ghost danger", glyph: "trash", iconOnly: true }),
    );
    rows.push(row("files", entry, [tagList(c.tags), versionLabel(c.latest_version), time(c.updated_at), actions],
      () => app.detail(c.container_id, true)));
  }
  return rows;
}

function openLocal(path) {
  const origin = getTarget();
  return api("open", { path }).catch(error => {
    if (origin === getTarget()) throw error;
  });
}

function workspaceRows(app, items) {
  const labels = {
    untracked: "新增未追踪", modified: "有本地修改", missing: "本地缺失", interrupted: "上次检出中断",
  };
  return items.map(entry => {
    const directory = entry.local_kind === "directory";
    const group = directory && !entry.bundle && !entry.container_id;
    const aliases = entry.spelling_aliases?.join("、");
    const status = aliases ? "本地名称拼写不符" : entry.remote_missing ? "远端当前不可用" : labels[entry.state];
    let badge = "";
    if (!group && status && (entry.state !== "untracked" || entry.can_submit)) {
      badge = create("span", status, "badge");
      badge.dataset.status = entry.remote_missing ? "missing" : entry.state;
      if (entry.backup) badge.title = "备份位于 " + entry.backup;
    }
    const missing = entry.state === "missing";
    const interrupted = entry.state === "interrupted";
    const needsCheckout = missing || (interrupted && !entry.local_kind);
    const version = interrupted ? entry.version : null;
    const checkoutKey = missing || interrupted ? operationKey("checkout", entry.container_id, version) : undefined;
    const job = checkoutKey
      ? () => checkout(app, entry.container_id, { version, to: interrupted ? entry.path : null })
      : group ? () => submitDirectory(app, entry.path) : () => submitLocal(app, entry.path, entry.container_id);
    const control = aliases ? "" : workspaceActions(app, entry, job, checkoutKey, group);
    const name = entry.path === "." ? "工作区根目录" : entry.path.split("/").at(-1);
    const kind = entry.bundle ? "bundle" : directory ? "folder" : fileKind(name);
    const busyKey = needsCheckout && !aliases && !entry.remote_missing ? checkoutKey : undefined;
    const file = { key: entry.path, name, kind, busyKey, subtitle: aliases,
      tooltip: aliases ? `${name} · 本地实际路径：${aliases}` : undefined };
    const open = aliases ? () => show(`请将「${aliases}」改回「${entry.path}」后再提交。`)
      : entry.remote_missing && !entry.local_kind
        ? (entry.state === "interrupted" ? () => show("远端当前不可用。") : () => untrack(app, entry))
      : directory ? () => app.select("workspace", entry.path)
      : needsCheckout ? (app.state.server ? job : () => show("请先连接服务器再检出。"))
      : () => openLocal(entry.path);
    return row("workspace", file, [versionLabel(entry.restored_from ?? entry.version), badge, control], open);
  });
}

function localRows(app, entries, search) {
  return entries.map(({ path, kind }) => {
    const parts = path.split("/");
    const name = parts.pop();
    const subtitle = search ? parts.join("/") || "." : "";
    const directory = kind === "directory";
    const entry = { key: path, name, subtitle, kind: directory ? "folder" : fileKind(name) };
    return row("bundle", entry, [], directory
      ? () => app.select("workspace", path)
      : () => openLocal(path));
  });
}

function workspaceActions(app, entry, job, checkoutKey, group) {
  if (!app.state.server && !entry.remote_missing) return "";
  const recheck = () => action("重新检出", job, { busyKey: checkoutKey });
  if (entry.state === "interrupted") return entry.remote_missing ? "" : recheck();
  if (entry.remote_missing) return action("解除追踪", () => untrack(app, entry));
  if (!entry.can_submit) return "";
  if (entry.state !== "missing") return action(group ? "提交目录" : "提交", job, { busyKey: operationKey(group ? "directory" : "commit", entry.path) });
  const controls = create("div", null, "workspace-actions");
  controls.append(recheck(), action("同步删除", () => syncDelete(app, entry), { variant: "ghost danger" }));
  return controls;
}

function recycleRows(app, page) {
  return page.entries.map(entry => {
    const { recycle, container } = entry;
    const file = { key: recycle.recycle_id, ...containerLabel(container, page.bundles) };
    const job = () => restoreEntry(app, entry, file.kind === "bundle");
    const actions = create("div", null, "row-actions");
    actions.append(action("还原", job),
      action("彻底删除", () => purge(app, entry), { variant: "ghost danger", glyph: "trash", iconOnly: true }));
    return row("recycle", file, [tagList(container.tags), versionLabel(container.latest_version), time(recycle.recycled_at), actions], job);
  });
}

export function renderList(app, page, append) {
  const { view } = app.state;
  const localSearch = view === "workspace" && app.state.search;
  const layout = localSearch || (view === "workspace" && page.mode === "bundle") ? "bundle" : view;
  if ($("table").dataset.view !== layout) renderColumns(layout);
  if (view === "workspace") {
    const warning = $("bundle-warning");
    const messages = [];
    if (localSearch && page.name_conflicts) messages.push("已跳过 Unicode 写法冲突的本地名称。请在文件管理器中改名后重试。");
    if (localSearch && page.truncated) messages.push("仅显示部分匹配结果，请缩小搜索范围。");
    if (layout === "workspace") {
      const paths = new Set([...page.bundle_warnings, ...app.state.bundleWarnings]);
      for (const path of paths) {
        const name = path === "." ? "工作区根目录" : path;
        const reason = path.includes("/") ? "目录下已有文件容器。" : "目录包须在数据盘的子目录内创建。";
        messages.push("已忽略 " + name + " 中的 .zxsignore。" + reason);
      }
      if (app.state.server && page.entries.some(entry => entry.state === "missing" && !entry.spelling_aliases?.length && !entry.bundle && !entry.remote_missing)) {
        messages.push("本地缺失的文件可能已删除或移走。可重新检出，或确认将原容器移入回收站。");
      }
    }
    if (!localSearch && page.symlink_warnings.length) messages.push("已跳过符号链接 " + page.symlink_warnings.join("、") + "。");
    warning.hidden = !messages.length;
    warning.replaceChildren(...messages.map(message => create("span", message)));
  }
  const rows = layout === "files" ? fileRows(app, page)
    : layout === "recycle" ? recycleRows(app, page)
    : layout === "bundle" ? localRows(app, page.entries, localSearch) : workspaceRows(app, page.entries);
  const body = $("rows");
  const focused = view === "recycle" ? body.querySelector(".file-link:focus") : null;
  if (append) {
    const incoming = new Set(rows.map(row => row.dataset.rowKey));
    for (const row of Array.from(body.rows)) if (incoming.has(row.dataset.rowKey)) row.remove();
    body.append(...rows);
  } else body.replaceChildren(...rows);
  if (focused && !focused.isConnected) {
    const key = focused.closest("tr").dataset.rowKey;
    rows.find(row => row.dataset.rowKey === key)?.querySelector(".file-link").focus({ preventScroll: true });
  }
  renderListFooter(app.state);
}

export function renderListFooter({ cursor, view, search }) {
  const count = $("rows").rows.length;
  $("next").hidden = !cursor;
  $("count").textContent = (cursor ? "已加载 " : "") + count + " 项";
  if (count) $("empty").hidden = true;
  else empty(...(view === "workspace" && search ? ["没有匹配的文件。", "search"] : views[$("table").dataset.view].empty));
}

export function renderDetail(app, { container: { container_id: id, latest_version }, versions }) {
  const list = create("ol", null, "history-list");
  for (const version of versions.toReversed()) {
    const current = version.version === latest_version;
    const item = create("li", null, "version meta numeric");
    item.dataset.current = current;
    const info = create("div", null, "version-meta");
    info.append(versionLabel(version.version), create("span", bytes(version.size)));
    const summary = create("div", null, "version-summary");
    summary.append(info);
    if (current) summary.append(create("span", "now", "badge current-version"));
    summary.append(action("恢复到工作区", () => checkout(app, id, { version: version.version }), {
      glyph: "restore", iconOnly: true, busyKey: operationKey("checkout", id, version.version),
    }));
    item.append(summary, create("p", time(version.created_at), "version-meta"));
    list.append(item);
  }
  $("detail-content").replaceChildren(list);
  if (versions.length > 1) $("detail-content").append(action("裁剪历史", () => pruneHistory(app, id, versions)));
  $("details").hidden = false;
  $("details").scrollTop = 0;
}
