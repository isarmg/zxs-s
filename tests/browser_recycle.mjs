import assert from "node:assert/strict";
import { mkdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { startFixture, startPrepareFixture } from "./browser_fixture.mjs";
import { browserTest } from "./browser_test.mjs";

const test = browserTest();

test("an old purge confirmation cannot clear the newly selected server", { timeout: 30_000 }, async t => {
  const first = await startFixture(t);
  const second = await startFixture(t);
  for (const fixture of [first, second]) {
    const [file] = fixture.list("/" + fixture.folder);
    fixture.cli(fixture.mirror, "recycle", "move", file.container_id);
  }

  const page = await first.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(first.entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  await button("原件.txt").waitFor();
  await button("清空回收站").click();
  await dialog.getByText(/从在线回收盘列出的 1 项/).waitFor();
  first.cli(first.mirror, "login", second.endpoint);

  assert.equal(await page.locator("#server").textContent(), first.endpoint);
  let resume;
  const gate = new Promise(resolve => { resume = resolve; });
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "purge") await gate;
    await route.continue();
  });
  try {
    await dialog.getByRole("button", { name: "清空回收站", exact: true }).click();
    await dialog.getByRole("button", { name: "关闭", exact: true }).waitFor();
  } finally {
    resume();
  }
  await dialog.getByText(/工作区或服务器已切换/).waitFor();
  await dialog.getByRole("heading", { name: "清理未完成" }).waitFor();
  assert.equal(second.cli(second.mirror, "recycle").entries.length, 1);
  first.cli(first.mirror, "login", first.endpoint);
  assert.equal(first.cli(first.mirror, "recycle").entries.length, 1);
});

test("refreshing to another server closes the old folder confirmation", { timeout: 30_000 }, async t => {
  const first = await startFixture(t);
  const second = await startFixture(t);
  const page = await first.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(first.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").waitFor();
  first.cli(first.mirror, "login", second.endpoint);

  let started;
  let resume;
  const pending = new Promise(resolve => { started = resolve; });
  const gate = new Promise(resolve => { resume = resolve; });
  await page.route("**/api", async request => {
    if (request.request().postDataJSON().action === "session") {
      started();
      await gate;
    }
    await request.continue();
  });
  try {
    await button("刷新").click();
    await pending;
    await button("删除文件夹").click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("checkbox").check();
    resume();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#server").textContent(), second.endpoint);
    assert.equal(second.list("/" + second.folder).length, 1);
    assert.deepEqual(second.cli(second.mirror, "recycle").entries, []);
    first.cli(first.mirror, "login", first.endpoint);
    assert.equal(first.list("/" + first.folder).length, 1);
  } finally {
    resume();
    await page.unroute("**/api");
  }
});

test("retrying folder deletion shows its receipt when refreshing the list fails", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const confirm = dialog.getByRole("button", { name: "删除", exact: true });
  const operation = (action, status) => page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === action && reply.status() === status);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("删除文件夹").click();

  const refused = operation("delete_folder", 409);
  await confirm.click();
  assert.equal((await (await refused).json()).reason, "folder_not_empty");
  await dialog.getByRole("alert").getByText(/递归/).waitFor();
  assert.equal(await dialog.getByRole("checkbox").isChecked(), false);
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries, []);
  await dialog.getByRole("checkbox").check();

  let rejectList = true;
  await page.route("**/api", route => {
    if (!rejectList || route.request().postDataJSON().action !== "list") return route.continue();
    rejectList = false;
    return route.fulfill({ status: 502, json: { message: "fixture follow-up listing unavailable" } });
  });
  const accepted = operation("delete_folder", 200);
  const listing = operation("list", 502);
  await confirm.click();
  const reply = await accepted;
  assert.equal(reply.request().postDataJSON().recursive, true);
  const { tree } = await reply.json();
  assert.deepEqual(tree.files.map(entry => entry.container_id), [file.container_id]);
  assert.deepEqual([tree.remaining_files, tree.remaining_folders], [0, 0]);
  await listing;
  await dialog.waitFor({ state: "hidden" });
  assert.ok(await button("资料").isVisible());
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries.map(({ container }) => container.container_id),
    [file.container_id]);
  await page.locator("#notice").getByText("已回收 1 个文件，已删除 1 个源目录。", { exact: true }).waitFor();
  await button("刷新").click();
  await button("资料").waitFor({ state: "detached" });
});

for (const [moving, title, reconnect] of [
  [true, "a cross-disk directory move retains the first new ID and reports the file that could not move"],
  [false, "recursive recycle retains the first archive ID and reports the file that could not be recycled"],
  [false, "recursive recycle keeps its partial receipt when a newer form closes and the workspace must reconnect", true],
]) test(title, { timeout: 45_000 }, async t => {
  const mutations = [];
  const reachedSecond = Promise.withResolvers();
  const release = Promise.withResolvers();
  t.after(release.resolve);
  const fixture = await startFixture(t, { secondDisk: moving, async observeServer(request, response) {
    const pathname = new URL(request.url, "http://localhost").pathname;
    const match = (moving ? /^\/containers\/([0-9a-f]+)\/move$/ : /^\/containers\/([0-9a-f]+)$/).exec(pathname);
    if (!match || request.method !== (moving ? "POST" : "DELETE")) return;
    mutations.push(match[1]);
    if (mutations.length === 2) {
      reachedSecond.resolve();
      await release.promise;
      if (reconnect) return fixture.restart("changed-after-first-archive");
      response.writeHead(503, { "content-type": "application/json" });
      response.end(JSON.stringify({ message: "fixture file operation unavailable" }));
    }
  } });
  const { browser, entrance, source, folder } = fixture;
  for (const name of ["extra.txt", "额外.txt"]) {
    const path = folder + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }
  const original = (await fixture.cliAsync(source, "ls", "/" + folder)).containers;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button(moving ? "移动或重命名文件夹" : "删除文件夹").click();
  if (moving) {
    await dialog.getByRole("textbox", { name: "目录路径", exact: true }).fill("/disk1");
  } else {
    await dialog.getByRole("checkbox").check();
  }
  const action = moving ? "move_folder" : "delete_folder";
  const isOperation = request => request.url().endsWith("/api") && request.postDataJSON().action === action;
  const calls = [];
  page.on("request", request => { if (isOperation(request)) calls.push(request); });
  const receipt = page.waitForResponse(response => isOperation(response.request()));
  await dialog.getByRole("button", { name: moving ? "保存" : "删除", exact: true }).click();
  try {
    await reachedSecond.promise;
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#transfers progress").waitFor();
    assert.ok(await button(moving ? "移动或重命名文件夹" : "删除文件夹").isDisabled());
    if (!moving) {
      await button("工作区").click();
      await button("选择工作区").click();
      await dialog.getByRole("textbox", { name: "工作区目录" }).fill("/unsaved-workspace-choice");
    }
  } finally {
    release.resolve();
  }
  const { tree, password_rejected } = await (await receipt).json();
  assert.equal(password_rejected, Boolean(reconnect));
  const [done, ...remaining] = original;
  assert.equal(calls.length, 1);
  assert.deepEqual(mutations, [done.container_id, remaining[0].container_id]);
  assert.deepEqual(tree.files.map(file => file.container_id), [done.container_id]);
  assert.deepEqual([tree.remaining_files, tree.remaining_folders, tree.removed_folders], [2, 1, []]);
  const output = moving ? dialog : page.locator("#notice");
  if (moving) await dialog.getByRole("heading", { name: "目录操作未完成" }).waitFor();
  await output.getByText(/还有 2 个文件和 1 个源目录未确认完成/).waitFor();
  if (!reconnect) assert.match(tree.failure.reason, /fixture file operation unavailable/);
  await output.getByText(tree.failure.reason, { exact: false }).waitFor();
  if (!moving) {
    assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
    assert.equal(await dialog.getByRole("textbox", { name: "工作区目录" }).inputValue(), "/unsaved-workspace-choice");
  }
  if (reconnect) {
    await dialog.getByRole("button", { name: "取消", exact: true }).click();
    await dialog.getByRole("heading", { name: "连接服务器" }).waitFor();
    assert.ok(await output.getByText(/已回收 1 个文件/).isVisible());
    await fixture.restart("browser-fixture-password");
    await fixture.cliAsync(source, "login", fixture.endpoint);
  }
  assert.deepEqual((await fixture.cliAsync(source, "ls", "/" + folder)).containers, remaining);
  if (moving) {
    const pending = remaining[1], path = "/" + folder + "/" + pending.name;
    assert.deepEqual(tree.remaining_move_ids, { [path]: pending.container_id });
    await dialog.getByText(`尚未尝试：${path} → /disk1/资料/${pending.name}（原 ID ${pending.container_id}）`, { exact: true }).waitFor();
    await dialog.getByText(/核对源和目标.*不要重新移动整个目录/).waitFor();
    const [moved] = (await fixture.cliAsync(source, "ls", "/disk1/资料")).containers;
    assert.deepEqual([moved.name, tree.files[0].new_container_id], [done.name, moved.container_id]);
    assert.notEqual(moved.container_id, done.container_id);
  } else {
    const [entry] = (await fixture.cliAsync(source, "recycle", "ls")).entries;
    assert.deepEqual([entry.container.container_id, tree.files[0].recycle_id], [done.container_id, entry.recycle.recycle_id]);
  }
});

test("a stale workspace deletion asks again before recycling the newer version", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, data } = fixture;
  const name = "原件.txt";
  const [original] = fixture.list("/" + folder);
  fixture.cli(mirror, "checkout", original.container_id);
  await rm(join(mirror, folder, name));
  await fixture.updateOriginal("updated from another workspace");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await row.getByRole("button", { name: "同步删除", exact: true }).click();
  await dialog.getByText(/回收服务器上的 v1/).waitFor();
  await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.getByText(/服务器上已有更新的 v2/).waitFor();
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await row.getByRole("button", { name: "同步删除", exact: true }).waitFor();

  assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries, []);
  assert.equal(await readFile(join(data, folder, name, "v000002", name), "utf8"),
    "updated from another workspace");
  const [tracked] = fixture.cli(mirror, "status").entries;
  assert.deepEqual([tracked.path, tracked.state, tracked.version], [folder + "/" + name, "missing", 1]);
});

for (const custom of [false, true]) test(`sync-delete reconfirms the exact server path for a ${custom ? "custom checkout" : "mirror"}`, { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const args = custom ? ["--to", folder + "/副本.txt"] : [];
  const { local } = fixture.cli(mirror, "checkout", file.container_id, ...args);
  await rm(join(mirror, local));
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const confirm = dialog.getByRole("button", { name: "移入回收站", exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  await dialog.getByText("/" + folder + "/" + file.name, { exact: true }).waitFor();
  await dialog.getByText(/整个容器及全部版本/).waitFor();

  for (const name of ["重命名.txt", "再次移动.txt"]) {
    fixture.cli(source, "patch", file.container_id, "--name", name);
    await confirm.click();
    await dialog.getByText("/" + folder + "/" + name, { exact: true }).waitFor();
    await dialog.getByText(/远端路径已改变.*整个容器及全部版本/).waitFor();
    assert.deepEqual(fixture.cli(mirror, "recycle").entries, []);
  }
  await confirm.click();
  await dialog.waitFor({ state: "hidden" });
  const [{ container }] = fixture.cli(mirror, "recycle").entries;
  assert.deepEqual([container.name, container.container_id], ["再次移动.txt", file.container_id]);
  assert.ok(!fixture.cli(mirror, "status").entries.some(row => row.path === local || row.container_id === file.container_id));
});

test("custom sync-delete confirms the observed version and asks again if it changes", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const { local } = fixture.cli(mirror, "checkout", file.container_id, "--to", folder + "/副本.txt");
  await rm(join(mirror, local));
  await fixture.updateOriginal("second version before opening the dialog");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const confirm = dialog.getByRole("button", { name: "移入回收站", exact: true });
  const attempts = [];
  page.on("request", request => {
    if (!request.url().endsWith("/api")) return;
    const body = request.postDataJSON();
    if (body.action === "sync_delete") attempts.push(body);
  });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  const expected = { action: "sync_delete", path: local, expected_container: file.container_id,
    expected_path: file.folder + "/" + file.name };
  await dialog.getByText(expected.expected_path, { exact: true }).waitFor();
  assert.match(await dialog.innerText(), /服务器上已有更新的 v2.*整个容器及全部版本/);
  assert.deepEqual(attempts, []);

  await fixture.updateOriginal("third version during confirmation");
  await confirm.click();
  await dialog.getByText(/服务器上已有更新的 v3/).waitFor();
  assert.deepEqual(attempts, [{ ...expected, expected_version: 2 }]);
  assert.deepEqual(fixture.cli(mirror, "recycle").entries, []);
  await confirm.click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(attempts, [2, 3].map(expected_version => ({ ...expected, expected_version })));
  const [{ container }] = fixture.cli(mirror, "recycle").entries;
  assert.deepEqual([container.container_id, container.latest_version], [file.container_id, 3]);
});

test("sync-delete offers explicit untracking when a custom checkout is already recycled", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const { local } = fixture.cli(mirror, "checkout", file.container_id, "--to", folder + "/副本.txt");
  await rm(join(mirror, local));
  fixture.cli(source, "recycle", "move", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  await dialog.getByRole("alert").getByText(/远端文件当前不可用，未执行回收/).waitFor();
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  const tracked = () => fixture.cli(mirror, "status").entries.some(row => row.container_id === file.container_id);
  assert.ok(tracked());
  await button("同步删除").click();
  await dialog.getByRole("button", { name: "解除追踪", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.ok(!tracked());
  assert.equal(fixture.cli(mirror, "recycle").entries[0].container.container_id, file.container_id);
});

test("unclassified deletion conflicts preserve the server message and do not request a newer version", { timeout: 30_000 }, async t => {
  const requests = [];
  let reason;
  const fixture = await startFixture(t, { observeServer(request, response) {
    if (!request.url.startsWith("/containers")) return;
    requests.push([request.method, request.url]);
    if (request.method === "DELETE") {
      response.writeHead(409, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ code: "conflict", reason, message: "fixture conflict " + (reason ?? "unclassified") }));
    }
  } });
  const { browser, entrance, folder, mirror } = fixture;
  const { containers: [file] } = await fixture.cliAsync(mirror, "ls", "/" + folder);
  await fixture.cliAsync(mirror, "checkout", file.container_id);
  await rm(join(mirror, folder, file.name));
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href);
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  for (reason of [undefined, "unknown_conflict"]) {
    requests.length = 0;
    await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
    await dialog.getByRole("alert").getByText("HTTP 409: fixture conflict " + (reason ?? "unclassified"), { exact: true }).waitFor();
    assert.ok(await dialog.getByText(/回收服务器上的 v1/).isVisible());
    const path = encodeURIComponent("/" + folder + "/" + file.name);
    assert.deepEqual(requests, [["DELETE", "/containers/" + file.container_id + "?expected_version=1&expected_path=" + path]]);
  }
});

test("sync deletion reports a file restored locally while confirmation is open", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [original] = fixture.list("/" + folder);
  const local = join(mirror, folder, original.name);
  fixture.cli(mirror, "checkout", original.container_id);
  await rm(local);
  await fixture.updateOriginal("updated from another workspace");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const details = [];
  page.on("request", request => {
    if (request.url().endsWith("/api") && ["summary", "detail"].includes(request.postDataJSON().action)) details.push(request);
  });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  await dialog.getByText(/回收服务器上的 v1/).waitFor();

  await writeFile(local, "restored local contents");
  await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.getByRole("alert").getByText(/仅适用于本地已缺失/).waitFor();
  await dialog.getByText(/回收服务器上的 v1/).waitFor();
  assert.equal(details.length, 0);
  assert.equal(await readFile(local, "utf8"), "restored local contents");
  assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries, []);
});

test("a stale sync-delete confirmation cannot recycle a replacement with the same version", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const other = folder + "/另一个文件.txt";
  const path = folder + "/" + original.name;
  await writeFile(join(source, other), "replacement contents");
  const { data: { container: replacement } } = fixture.cli(source, "commit", other);
  assert.equal(original.latest_version, replacement.latest_version);
  fixture.cli(mirror, "checkout", original.container_id);
  await rm(join(mirror, path));

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  const row = page.getByRole("row").filter({ has: button(original.name) });
  await row.getByRole("button", { name: "同步删除", exact: true }).click();
  await dialog.getByText(/回收服务器上的 v1/).waitFor();

  fixture.cli(mirror, "untrack", path);
  fixture.cli(mirror, "checkout", replacement.container_id, "--to", path);
  await rm(join(mirror, path));
  await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.getByRole("alert").getByText(/本地追踪对象已更换/).waitFor();
  assert.deepEqual(new Set(fixture.list("/" + folder).map(file => file.container_id)),
    new Set([original.container_id, replacement.container_id]));
  assert.deepEqual(fixture.cli(mirror, "recycle").entries, []);
  assert.equal(fixture.cli(mirror, "status").entries[0].container_id, replacement.container_id);
});

test("a stale untrack confirmation cannot drop a replacement at the same path", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const path = folder + "/" + original.name;
  const local = join(mirror, path);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", original.container_id);
  fixture.cli(source, "recycle", "move", original.container_id);
  assert.deepEqual(fixture.cli(mirror, "sync").remote_missing, [path]);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const untrack = page.getByRole("table", { name: "工作区", exact: true })
    .getByRole("button", { name: "解除追踪", exact: true });
  const confirm = dialog.getByRole("button", { name: "解除追踪", exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await untrack.click();
  await confirm.waitFor();

  const other = folder + "/另一个文件.txt";
  await writeFile(join(source, other), "replacement contents");
  const { data: { container: replacement } } = fixture.cli(source, "commit", other, "--name", original.name);
  fixture.cli(mirror, "untrack", path);
  await rm(local);
  fixture.cli(mirror, "checkout", replacement.container_id);
  const localEntry = () => fixture.cli(mirror, "status").entries.find(entry => entry.path === path);
  assert.equal(localEntry().container_id, replacement.container_id);

  const staleResponse = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "untrack");
  await confirm.click();
  const response = await staleResponse;
  assert.equal(response.ok(), false, "stale confirmation returned HTTP " + response.status());
  await dialog.getByRole("alert").getByText(/本地追踪对象已更换/).waitFor();
  assert.equal(localEntry().container_id, replacement.container_id);
  assert.equal(await readFile(local, "utf8"), "replacement contents");
  assert.equal(fixture.list("/" + folder)[0].container_id, replacement.container_id);

  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  fixture.cli(source, "recycle", "move", replacement.container_id);
  await button("同步已追踪").click();
  await page.getByText("1 项远端不可用。", { exact: true }).waitFor();
  await untrack.click();
  await confirm.click();
  await dialog.waitFor({ state: "hidden" });
  assert.equal(localEntry().state, "untracked");
  assert.equal(await readFile(local, "utf8"), "replacement contents");
});

test("the recycle view restores history and confirms single and bulk purge", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, data } = fixture;
  await fixture.updateOriginal("published second version");
  const archivedNames = ["原件.txt", "单独删除.txt", "批量清空.txt"];
  for (const name of archivedNames.slice(1)) {
    await writeFile(join(source, folder, name), name);
    fixture.cli(source, "commit", folder + "/" + name);
  }
  const original = fixture.list("/" + folder).find(item => item.name === "原件.txt");
  const draft = join(mirror, folder, original.name);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", original.container_id);
  await writeFile(draft, "keep this unsent local draft");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const details = page.locator("#details");
  const dialog = page.getByRole("dialog");
  const confirm = async name => {
    await dialog.getByRole("button", { name, exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  assert.equal(await button("rec0").count(), 0);
  await button("disk0").click();
  await button("资料").click();
  await row("原件.txt").getByRole("button", { name: "原件.txt", exact: true }).click();
  await details.getByRole("heading", { name: "历史版本", exact: true }).waitFor();
  assert.equal(await details.getByRole("button", { name: "移动或重命名", exact: true }).count(), 0);
  assert.equal(await details.getByRole("button", { name: "移入回收站", exact: true }).count(), 0);
  const recycle = async name => {
    await row(name).getByRole("button", { name: "移入回收站", exact: true }).click();
    await confirm("移入回收站");
    await row(name).waitFor({ state: "hidden" });
  };
  await recycle("单独删除.txt");
  assert.ok(await page.getByRole("complementary", { name: "原件.txt", exact: true }).isVisible());
  await recycle("原件.txt");
  await details.waitFor({ state: "hidden" });
  await recycle("批量清空.txt");
  assert.deepEqual(fixture.list("/" + folder), []);
  await button("回收站").click();
  assert.equal(await page.getByRole("columnheader", { name: "原目录" }).count(), 0);
  const restore = row("原件.txt").getByRole("button", { name: "还原", exact: true });
  assert.equal(await restore.evaluate(control => getComputedStyle(control).borderTopWidth), "0px");
  await restore.click();
  await dialog.getByRole("textbox", { name: "名称" }).fill("已还原.txt");
  const destination = dialog.getByRole("textbox", { name: "目标目录" });
  assert.equal(await destination.inputValue(), "");
  assert.equal(await destination.getAttribute("required"), "");
  await destination.fill("/disk0/已还原");
  await confirm("还原");
  await row("原件.txt").waitFor({ state: "hidden" });
  const [restored] = fixture.list("/disk0/已还原");
  assert.notEqual(restored.container_id, original.container_id);
  assert.deepEqual([restored.name, restored.latest_version], ["已还原.txt", 2]);
  const target = join(mirror, "disk0/已还原/已还原.txt");
  await assert.rejects(stat(target), { code: "ENOENT" });
  assert.equal(fixture.cli(mirror, "status").entries[0].container_id, original.container_id);
  assert.equal(await readFile(draft, "utf8"), "keep this unsent local draft");
  const restoredPath = join(data, "disk0/已还原/已还原.txt");
  assert.equal(await readFile(join(restoredPath, "v000001/原件.txt"), "utf8"), "published content");
  assert.equal(await readFile(join(restoredPath, "v000002/原件.txt"), "utf8"), "published second version");

  await row("单独删除.txt").getByRole("button", { name: "彻底删除", exact: true }).click();
  await confirm("彻底删除");
  await row("单独删除.txt").waitFor({ state: "hidden" });
  await row("批量清空.txt").waitFor();
  await button("清空回收站").click();
  await confirm("取消");
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries.map(entry => entry.container.name), ["批量清空.txt"]);

  await button("清空回收站").click();
  await confirm("清空回收站");
  await page.getByText("回收站为空。", { exact: true }).waitFor();
  assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries, []);
  assert.equal(fixture.list("/disk0/已还原")[0].container_id, restored.container_id);

  await button("文件").click();
  await button("disk0").click();
  await button("已还原").click();
  await button("已还原.txt").click();
  const checkout = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "checkout");
  await details.locator(".version").filter({ has: page.getByText("v2", { exact: true }) })
    .getByRole("button", { name: "恢复到工作区", exact: true }).click();
  const receipt = await checkout;
  assert.deepEqual([receipt.status(), receipt.request().postDataJSON().id], [200, restored.container_id]);
  assert.equal(await readFile(target, "utf8"), "published second version");
  assert.equal(await readFile(draft, "utf8"), "keep this unsent local draft");
});

for (const [mutation, keepRow] of [["restore", true], ["recycle", true], ["recycle", false]]) {
  const control = keepRow ? "a remaining recycle row" : "the refresh button";
  test(`a delayed ${mutation} leaves keyboard focus on ${control}`, { timeout: 30_000 }, async t => {
    const fixture = await startFixture(t);
    const { browser, entrance, folder, source } = fixture;
    const [file] = fixture.list("/" + folder);
    const restoring = mutation === "restore";
    for (const name of ["存档一.txt", "存档二.txt", "存档三.txt"]) {
      const path = folder + "/" + name;
      await writeFile(join(source, path), name);
      const { data: { container } } = fixture.cli(source, "commit", path);
      fixture.cli(source, "recycle", "move", container.container_id);
    }
    if (restoring) fixture.cli(source, "recycle", "move", file.container_id);
    const page = await browser.newPage();
    page.setDefaultTimeout(8_000);
    const button = name => page.getByRole("button", { name, exact: true });
    const row = name => page.getByRole("row").filter({ has: button(name) });
    const dialog = page.getByRole("dialog");
    const labels = page.locator("#rows .file-link");
    const focused = locator => locator.evaluate(node => node === document.activeElement);
    const label = restoring ? "还原" : "移入回收站";
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    if (restoring) await button("回收站").click();
    else {
      await button("disk0").click();
      await button("资料").click();
    }
    await row(file.name).getByRole("button", { name: label, exact: true }).click();
    if (restoring) await dialog.getByRole("textbox", { name: "目标目录" }).fill("/" + folder);

    const accepted = Promise.withResolvers();
    const release = Promise.withResolvers();
    const requests = [];
    await page.route("**/api", async route => {
      if (route.request().postDataJSON().action !== mutation) return route.continue();
      assert.equal(route.request().headers()["x-zxs-transfer"], undefined);
      requests.push(route.request().postDataJSON());
      const response = await route.fetch();
      accepted.resolve(response.status());
      await release.promise;
      await route.fulfill({ response });
    });
    try {
      await dialog.getByRole("button", { name: label, exact: true }).click();
      assert.equal(await accepted.promise, 200);
      if (restoring) await dialog.getByRole("button", { name: "关闭", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
      if (!restoring) await button("回收站").click();
      await button("存档一.txt").waitFor();
      const names = await labels.evaluateAll(nodes => nodes.map(node => node.getAttribute("aria-label")));
      const remaining = names.filter(name => name !== file.name);
      assert.equal(remaining.length, 3);
      const current = remaining[1];
      const toolbar = button("刷新");
      await toolbar.focus();
      if (keepRow) {
        for (let i = 0; i <= names.indexOf(current); i++) await page.keyboard.press("ArrowDown");
        assert.ok(await focused(button(current)));
      }

      release.resolve();
      await page.locator("#notice").getByText(restoring ? "文件已还原。" : "已移入回收站。", { exact: true }).waitFor();
      assert.equal(await row(file.name).count(), restoring ? 0 : 1);
      assert.ok(await focused(keepRow ? button(current) : toolbar));
      if (keepRow) {
        const updated = await labels.evaluateAll(nodes => nodes.map(node => node.getAttribute("aria-label")));
        await page.keyboard.press("ArrowDown");
        assert.ok(await focused(button(updated[updated.indexOf(current) + 1])));
      }
      assert.equal(requests.length, 1);
    } finally {
      release.resolve();
      await page.unrouteAll({ behavior: "wait" });
    }
  });
}

for (const action of ["restore", "purge"]) {
  test(`a stale recycle ${action} refreshes the list and keeps its dialog warning`, { timeout: 30_000 }, async t => {
    const fixture = await startFixture(t);
    const { browser, entrance, folder, source } = fixture;
    const [file] = fixture.list(`/${folder}`);
    const other = "仍在回收站.txt";
    await writeFile(join(source, folder, other), "unrelated archive contents");
    const { data: { container } } = fixture.cli(source, "commit", `${folder}/${other}`);
    const { recycle } = fixture.cli(source, "recycle", "move", file.container_id);
    fixture.cli(source, "recycle", "move", container.container_id);

    const page = await browser.newPage();
    page.setDefaultTimeout(8_000);
    const button = name => page.getByRole("button", { name, exact: true });
    const row = name => page.locator("#rows tr").filter({ hasText: name });
    const dialog = page.getByRole("dialog");
    const restoring = action === "restore";
    const label = restoring ? "还原" : "彻底删除";
    const destination = "/disk0/从另一端还原";
    const draft = "/disk0/工作区草稿目标";
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await button("回收站").click();
    await row(other).waitFor();
    await row(file.name).getByRole("button", { name: label, exact: true }).click();

    let peerRestore;
    if (restoring) {
      await dialog.getByRole("textbox", { name: "目标目录" }).fill(draft);
      fixture.cli(source, "recycle", "purge", recycle.recycle_id);
    } else {
      peerRestore = fixture.cli(source, "restore", recycle.recycle_id, "--folder", destination);
    }
    assert.equal(await row(file.name).count(), 1);

    const requests = [];
    page.on("request", request => {
      if (request.url().endsWith("/api")) requests.push(request.postDataJSON().action);
    });
    const missing = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === action);
    await dialog.getByRole("button", { name: label, exact: true }).click();
    assert.equal((await missing).status(), 404);
    await dialog.getByRole("alert").getByText(/recycle entry not found/).waitFor();
    await row(file.name).waitFor({ state: "detached" });
    assert.equal(await row(other).count(), 1);
    assert.deepEqual(requests, [action, "recycle_list"]);
    assert.equal(await dialog.getByRole("heading").textContent(), restoring ? "还原文件" : "彻底删除");
    if (restoring) {
      assert.equal(await dialog.getByRole("textbox", { name: "目标目录" }).inputValue(), draft);
    } else {
      assert.notEqual(peerRestore.container_id, file.container_id);
      assert.equal(fixture.list(destination)[0].container_id, peerRestore.container_id);
    }
    assert.deepEqual(fixture.cli(source, "recycle", "ls").entries.map(entry => entry.container.container_id),
      [container.container_id]);
  });
}

test("recycle restoration preserves the suffix of recognized directory bundles", { timeout: 90_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, mirror, source } = fixture;
  const archive = Buffer.from("UEsFBgAAAAAAAAAAAAAAAAAAAAAAAA==", "base64");
  const member = "成员.txt";
  async function publishAndRecycle(name, bundle) {
    const path = "disk0/" + name;
    if (bundle) {
      await mkdir(join(source, path));
      await writeFile(join(source, path, member), name);
      fixture.cli(source, "init-bundle", path);
    } else {
      await writeFile(join(source, path), archive);
    }
    const { container } = fixture.cli(source, "commit", path).data;
    assert.equal(fixture.cli(mirror, "checkout", container.container_id).bundle, bundle);
    return fixture.cli(source, "recycle", "move", container.container_id);
  }
  const cases = [
    { before: "原项目.zip", name: "恢复项目.zip", expected: "恢复项目.zip", bundle: true, invalid: "恢复项目" },
    { before: "原隐藏项目.zip", name: ".zip", expected: ".zip", bundle: true },
    { before: "原大写项目.zip", name: "保留大写.ZIP", expected: "保留大写.ZIP", bundle: true },
    { before: "原压缩包.zip", name: "主动去后缀", expected: "主动去后缀", bundle: false },
  ];
  const archived = new Map();
  for (const { before, bundle } of cases) archived.set(before, await publishAndRecycle(before, bundle));
  const cli = await publishAndRecycle("原CLI文件.zip", false);
  fixture.cli(mirror, "restore", cli.recycle.recycle_id, "--folder", "/disk0/cli", "--name", "CLI明示无后缀");
  assert.equal(fixture.list("/disk0/cli")[0].name, "CLI明示无后缀");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const destination = dialog.getByRole("textbox", { name: "目标目录" });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  for (const { before, name, expected, bundle, invalid } of cases) {
    const row = page.getByRole("row").filter({ has: button(before) });
    const kind = bundle ? "bundle" : "archive";
    await row.locator(`[data-kind=${kind}]`).waitFor();
    await row.getByRole("button", { name: "还原", exact: true }).click();
    const nameField = dialog.getByRole("textbox", { name: "名称" });
    assert.equal(await destination.getAttribute("placeholder"), "/数据盘/目录");
    await destination.fill("/disk0/已还原");
    if (invalid) {
      await nameField.fill(invalid);
      await dialog.getByRole("button", { name: "还原", exact: true }).click();
      await dialog.getByRole("alert").getByText(/目录包名称须以 \.zip 结尾/).waitFor();
      assert.equal(await nameField.inputValue(), invalid);
    }
    await nameField.fill(name);
    const pending = page.waitForResponse(response => response.url().endsWith("/api") &&
      response.request().postDataJSON().action === "restore");
    await dialog.getByRole("button", { name: "还原", exact: true }).click();
    const response = await pending;
    assert.equal(response.status(), 200);
    const result = await response.json();
    assert.equal(result.container.name, expected);
    assert.notEqual(result.container.container_id, archived.get(before).container.container_id);
    assert.deepEqual(result.issues, []);
    await dialog.waitFor({ state: "hidden" });
    const local = join(mirror, "disk0/已还原", expected);
    const original = join(mirror, "disk0", before);
    await assert.rejects(stat(local), { code: "ENOENT" });
    assert.equal(fixture.cli(mirror, "checkout", result.container.container_id).bundle, bundle);
    if (bundle) {
      assert.equal(await readFile(join(local, member), "utf8"), before);
      assert.equal(await readFile(join(original, member), "utf8"), before);
    } else {
      assert.deepEqual(await readFile(local), archive);
      assert.deepEqual(await readFile(original), archive);
    }
  }
});

test("recycle confirmation distinguishes same-name files on different disks", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t, { secondDisk: true });
  const { browser, entrance, folder, source } = fixture;
  const [first] = fixture.list(`/${folder}`);
  const secondFolder = "disk1/归档";
  const secondPath = `${secondFolder}/${first.name}`;
  await mkdir(join(source, secondFolder), { recursive: true });
  await writeFile(join(source, secondPath), "other disk data");
  fixture.cli(source, "commit", secondPath, "--tag", "备用");
  await writeFile(join(source, secondPath), "updated on the other disk");
  const { data: { container: second } } = fixture.cli(source, "commit", secondPath);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = path => page.getByRole("row").filter({ has: page.getByText(path, { exact: true }) });
  const dialog = page.getByRole("dialog");

  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(first.name);
  const folders = [`/${folder}`, `/${secondFolder}`];
  for (const [index, path] of folders.entries()) {
    await row(path).getByRole("button", { name: "移入回收站", exact: true }).click();
    const version = [first, second][index].latest_version;
    assert.equal(await dialog.locator("#dialog-body").textContent(), `「${path}/${first.name}」（v${version}）将移入回收站，可从回收站还原。`);
    if (index === 0) {
      await dialog.getByRole("button", { name: "取消", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
    }
  }
  await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await row(folders[1]).waitFor({ state: "hidden" });
  assert.equal(fixture.list(folders[0])[0].container_id, first.container_id);
  assert.deepEqual(fixture.cli(source, "recycle", "ls").entries.map(entry => entry.container.container_id), [second.container_id]);

  fixture.cli(source, "recycle", "move", first.container_id);
  await button("回收站").click();
  const archives = page.getByRole("row").filter({ has: button(first.name) });
  const backup = archives.filter({ has: page.getByText("备用", { exact: true }) });
  await archives.filter({ has: page.getByText("v1", { exact: true }) }).waitFor();
  await backup.getByText("v2", { exact: true }).waitFor();
  const recycledAt = await backup.locator(".time-column").textContent();
  await backup.getByRole("button", { name: "彻底删除", exact: true }).click();
  assert.equal(await dialog.locator("#dialog-body").textContent(), `将彻底删除「${first.name} · v2 · ${recycledAt} · 备用」的全部版本。`);
  await dialog.getByRole("button", { name: "彻底删除", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await backup.waitFor({ state: "hidden" });
  assert.deepEqual(fixture.cli(source, "recycle", "ls").entries.map(entry => entry.container.container_id), [first.container_id]);
});

for (const [reason, change, advice] of [
  ["path_changed", "move", "刷新并确认新位置"],
  ["version_changed", "append", "刷新版本信息后重新确认"],
]) test(`recycle confirmation refuses a concurrent ${change} without archiving the file`, { timeout: 30_000 }, async t => {
  let capture = false;
  const requests = [];
  const fixture = await startFixture(t, { observeServer(request) {
    if (capture) {
      const url = new URL(request.url, "http://localhost");
      requests.push([request.method, url.pathname, Object.fromEntries(url.searchParams)]);
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const path = `${folder}/${file.name}`;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) }).getByRole("button", { name: "移入回收站" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByText(`「/${path}」（v1）将移入回收站，可从回收站还原。`, { exact: true }).waitFor();
  const destination = change === "move" ? "/disk0/新位置" : "/" + folder;
  if (change === "move") {
    await fixture.cliAsync(source, "patch", file.container_id, "--folder", destination);
  } else {
    await writeFile(join(source, path), "another revision");
    await fixture.cliAsync(source, "commit", path);
  }
  capture = true;
  const reply = page.waitForResponse(r => r.url().endsWith("/api") && r.request().postDataJSON().action === "recycle");
  await dialog.getByRole("button", { name: "移入回收站" }).click();
  const response = await reply;
  assert.deepEqual([response.status(), (await response.json()).reason], [409, reason]);
  await dialog.getByRole("alert").getByText(advice, { exact: false }).waitFor();
  capture = false;
  assert.deepEqual(requests, [["DELETE", "/containers/" + file.container_id, { expected_version: "1", expected_path: "/" + path }]]);
  const { containers: [preserved] } = await fixture.cliAsync(source, "ls", destination);
  assert.deepEqual([preserved.container_id, preserved.latest_version], [file.container_id, change === "move" ? 1 : 2]);
  assert.deepEqual((await fixture.cliAsync(source, "recycle", "ls")).entries, []);
});

async function checkRestoreNoticeAfterSessionLoss(t, dismissed) {
  let fixture;
  let expireOnRefresh = false;
  fixture = await startFixture(t, { async observeServer(request) {
    if (expireOnRefresh && request.method === "GET" && request.url.split("?")[0] === "/recycle") {
      expireOnRefresh = false;
      await fixture.restart("changed-after-restore");
    }
  } });
  const { browser, entrance, folder, source, data } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", `/${folder}`);
  await fixture.cliAsync(source, "recycle", "move", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  await button("还原").click();
  const destination = "/disk0/已还原";
  await dialog.getByRole("textbox", { name: "目标目录" }).fill(destination);

  const isAction = (request, action) => request.url().endsWith("/api") && request.postDataJSON()?.action === action;
  const restored = page.waitForResponse(reply => isAction(reply.request(), "restore"));
  const reloaded = page.waitForResponse(reply => isAction(reply.request(), "recycle_list"));
  let attempts = 0;
  page.on("request", request => { if (isAction(request, "restore")) attempts += 1; });
  const accepted = Promise.withResolvers();
  const release = Promise.withResolvers();
  if (dismissed) {
    await page.route("**/api", async route => {
      if (!isAction(route.request(), "restore")) return route.continue();
      const response = await route.fetch();
      accepted.resolve(response.status());
      await release.promise;
      await route.fulfill({ response });
    });
  }
  try {
    expireOnRefresh = true;
    await dialog.getByRole("button", { name: "还原", exact: true }).click();
    if (dismissed) {
      assert.equal(await accepted.promise, 200);
      await dialog.getByRole("button", { name: "关闭", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
      release.resolve();
    }
    assert.equal((await restored).status(), 200);
    assert.equal((await reloaded).status(), 401);
    await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    assert.equal(attempts, 1);
    assert.equal(await readFile(join(data, destination, file.name, "v000001", file.name), "utf8"), "published content");
    await page.locator("#notice").getByText("文件已还原。", { exact: true }).waitFor();
  } finally {
    release.resolve();
    if (dismissed) await page.unrouteAll({ behavior: "wait" });
  }
}

test("a successful restore notice survives password rejection during the list refresh", { timeout: 30_000 },
  t => checkRestoreNoticeAfterSessionLoss(t, false));
test("a dismissed successful restore keeps its result through password rejection during refresh", { timeout: 30_000 },
  t => checkRestoreNoticeAfterSessionLoss(t, true));


for (const [switchWorkspace, title] of [
  [false, "an accepted recycle keeps its result when the same workspace reconnects"],
  [true, "a late recycle receipt does not notify a deliberately selected workspace"],
]) test(title, { timeout: 30_000 }, async t => {
  let fixture;
  let expireOnRefresh = false;
  fixture = await startFixture(t, { async observeServer(request) {
    if (expireOnRefresh && request.method === "GET" && request.url.split("?")[0] === "/containers") {
      expireOnRefresh = false;
      await fixture.restart("changed-after-recycle");
    }
  } });
  const { browser, entrance, folder, source, data, root } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const form = page.locator("#dialog-form");
  const isAction = (request, action) => request.url().endsWith("/api") && request.postDataJSON()?.action === action;
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) }).getByRole("button", { name: "移入回收站", exact: true }).click();
  await form.evaluate(element => {
    const submit = element.onsubmit;
    element.onsubmit = event => { element.completedRecycle = submit(event); };
  });
  const accepted = Promise.withResolvers();
  const release = Promise.withResolvers();
  let attempts = 0;
  await page.route("**/api", async route => {
    if (!isAction(route.request(), "recycle")) return route.continue();
    attempts++;
    const response = await route.fetch();
    accepted.resolve({ status: response.status(), body: await response.json() });
    await release.promise;
    await route.fulfill({ response });
  });
  try {
    await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
    const { status, body } = await accepted.promise;
    assert.deepEqual([status, body.container.container_id], [200, file.container_id]);
    await assert.rejects(readFile(join(data, folder, file.name, "v000001", file.name), "utf8"), { code: "ENOENT" });
    await dialog.waitFor({ state: "hidden" });
    let reloaded;
    if (switchWorkspace) {
      const workspace = join(root, "其他工作区");
      await mkdir(workspace);
      await button("工作区").click();
      await button("选择工作区").click();
      await dialog.getByRole("textbox", { name: "工作区目录", exact: true }).fill(workspace);
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
      await page.locator("#crumbs").getByRole("button", { name: basename(workspace), exact: true }).waitFor();
    } else {
      reloaded = page.waitForResponse(reply => isAction(reply.request(), "list"));
      expireOnRefresh = true;
    }
    release.resolve();
    if (reloaded) {
      assert.equal((await reloaded).status(), 401);
      await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    }
    await form.evaluate(element => element.completedRecycle);
    assert.equal(attempts, 1);
    const notice = page.locator("#notice");
    if (switchWorkspace) assert.ok(await notice.isHidden());
    else assert.equal(await notice.textContent(), "已移入回收站。");
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a retired view cannot reset a newer session at the same server address", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, data, endpoint } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "recycle", "move", file.container_id);
  const context = await browser.newContext();
  const page = await context.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const action = request => request.url().endsWith("/api") ? request.postDataJSON().action : null;
  let restores = 0;
  page.on("request", request => { if (action(request) === "restore") restores++; });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await page.locator("#rows").getByRole("button", { name: "disk0", exact: true }).waitFor();

  const oldListing = Promise.withResolvers(), forward = Promise.withResolvers();
  const oldSession = Promise.withResolvers(), release = Promise.withResolvers();
  let heldListing = false, heldSession = false;
  await page.route("**/api", async route => {
    const request = action(route.request());
    if (!heldListing && request === "recycle_list") {
      heldListing = true;
      oldListing.resolve();
      await forward.promise;
    } else if (!heldSession && request === "session") {
      heldSession = true;
      const snapshot = await route.fetch();
      oldSession.resolve(await snapshot.json());
      await release.promise;
      return route.fulfill({ response: snapshot });
    }
    await route.continue();
  });
  try {
    await button("回收站").click();
    await oldListing.promise;
    await button("工作区").click();
    await page.locator("#table[data-view=workspace]").waitFor();
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    const password = "changed-while-browsing";
    await fixture.restart(password);
    const rejected = page.waitForResponse(reply => action(reply.request()) === "recycle_list");
    forward.resolve();
    assert.equal((await rejected).status(), 401);
    assert.equal((await oldSession.promise).server, null);

    const other = await context.newPage();
    other.setDefaultTimeout(8_000);
    await other.goto(new URL("/", entrance).href, { waitUntil: "domcontentloaded" });
    const login = other.getByRole("dialog");
    await login.getByRole("textbox", { name: "服务器地址" }).fill(endpoint);
    await login.getByLabel("口令").fill(password);
    await login.getByRole("button", { name: "登录", exact: true }).click();
    await other.locator("#rows").getByRole("button", { name: "disk0", exact: true }).waitFor();
    await other.close();

    const current = page.waitForResponse(reply => action(reply.request()) === "session");
    await button("刷新").click();
    assert.equal((await (await current).json()).server, endpoint);
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    await button("回收站").click();
    await button("还原").click();
    await dialog.getByRole("textbox", { name: "目标目录" }).fill("/disk0/已还原");
    await dialog.getByRole("button", { name: "还原", exact: true }).click();
    const receipt = page.locator("#notice").getByText("文件已还原。", { exact: true });
    await receipt.waitFor();
    await dialog.waitFor({ state: "hidden" });

    const stale = page.waitForResponse(reply => action(reply.request()) === "session");
    release.resolve();
    assert.equal((await (await stale).json()).server, null);
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.equal(await page.locator("#server").textContent(), endpoint);
    assert.ok(await dialog.isHidden());
    assert.ok(await receipt.isVisible());
    assert.equal(restores, 1);
    assert.equal(await readFile(join(data, "disk0/已还原", file.name, "v000001", file.name), "utf8"), "published content");
  } finally {
    forward.resolve();
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkRestoreAfterExplicitContextChange(t, change) {
  const fixture = await startFixture(t);
  const second = change === "return" ? await startFixture(t) : null;
  const { browser, entrance, folder, source, data } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "recycle", "move", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const form = page.locator("#dialog-form");
  const accepts = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  await button("还原").click();
  await dialog.getByRole("textbox", { name: "目标目录" }).fill("/disk0/已还原");
  await form.evaluate(element => {
    const submit = element.onsubmit;
    element.onsubmit = event => { element.pendingRestore = submit(event); };
  });
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action !== "restore") return route.continue();
    const response = await route.fetch();
    accepts.resolve(response.status());
    await release.promise;
    await route.fulfill({ response });
  });
  try {
    await dialog.getByRole("button", { name: "还原", exact: true }).click();
    assert.equal(await accepts.promise, 200);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    if (change === "workspace") {
      const next = join(fixture.root, "第二个工作区");
      await mkdir(next);
      await button("工作区").click();
      await button("选择工作区").click();
      await dialog.getByRole("textbox", { name: "工作区目录" }).fill(next);
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await button("第二个工作区").waitFor();
    } else {
      const endpoints = second ? [second.endpoint, fixture.endpoint] : [null];
      for (const endpoint of endpoints) {
        if (endpoint) fixture.cli(source, "login", endpoint);
        else fixture.cli(source, "logout");
        await button("刷新").click();
        await page.locator("#server").getByText(endpoint || "尚未连接", { exact: true }).waitFor();
        await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
      }
    }
    release.resolve();
    await form.evaluate(element => element.pendingRestore);
    assert.ok(await page.locator("#notice").isHidden());
    assert.equal(await readFile(join(data, "disk0/已还原", file.name, "v000001", file.name), "utf8"), "published content");
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
}

for (const [change, title] of [
  ["logout", "a late restore does not report after a deliberate logout"],
  ["workspace", "a late restore does not report in a new workspace"],
  ["return", "a late restore does not report after switching servers and returning"],
]) test(title, { timeout: 30_000 }, t => checkRestoreAfterExplicitContextChange(t, change));

test("a successful restore keeps its result when the directory viewed during restore moves", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t, { secondDisk: true });
  const { browser, entrance, folder, source, data } = fixture;
  const name = "还原的文件.txt";
  const path = `${folder}/${name}`;
  const target = "/disk1/已还原";
  const published = "archived contents";
  await writeFile(join(source, path), published);
  const { data: { container } } = fixture.cli(source, "commit", path);
  fixture.cli(source, "recycle", "move", container.container_id);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const confirm = dialog.getByRole("button", { name: "还原", exact: true });
  const filename = dialog.getByRole("textbox", { name: "名称", exact: true });
  const destination = dialog.getByRole("textbox", { name: "目标目录", exact: true });
  const isAction = (request, action) => request.url().endsWith("/api") && request.postDataJSON()?.action === action;
  let attempts = 0;
  page.on("request", request => { if (isAction(request, "restore")) attempts += 1; });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  await page.getByRole("row").filter({ has: button(name) }).getByRole("button", { name: "还原", exact: true }).click();
  await filename.fill("原件.txt");
  await destination.fill("/" + folder);
  const rejected = page.waitForResponse(reply => isAction(reply.request(), "restore"));
  await confirm.click();
  assert.equal((await rejected).status(), 409);
  await dialog.getByRole("alert").waitFor();
  assert.equal(await destination.inputValue(), "/" + folder);
  assert.equal(fixture.cli(source, "recycle", "ls").entries[0].container.container_id, container.container_id);
  assert.equal(await readFile(join(data, folder, "原件.txt/v000001/原件.txt"), "utf8"), "published content");

  const restored = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (!isAction(route.request(), "restore")) return route.continue();
    const response = await route.fetch();
    restored.resolve({ status: response.status(), body: await response.json() });
    await release.promise;
    await route.fulfill({ response });
  });
  try {
    await filename.fill(name);
    await destination.fill(target);
    await confirm.click();
    const { status, body } = await restored.promise;
    assert.equal(status, 200);
    assert.notEqual(body.container.container_id, container.container_id);
    assert.equal(body.container.folder, target);
    assert.equal(await readFile(join(data, target.slice(1), name, "v000001", name), "utf8"), published);

    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    await button("文件").click();
    await button("disk0").click();
    await button("资料").click();
    await button("原件.txt").waitFor();
    fixture.cli(source, "mv-folder", "/" + folder, "/disk1/其他客户端移动");
    const stale = page.waitForResponse(reply => isAction(reply.request(), "list") && reply.status() === 404);
    release.resolve();
    assert.equal((await stale).request().postDataJSON().filter.folder, "/" + folder);
    await page.locator("#notice").getByText("文件已还原。", { exact: true }).waitFor();
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "根目录");
    assert.ok(await dialog.isHidden());
    assert.equal(attempts, 2);
    assert.deepEqual(fixture.cli(source, "recycle", "ls").entries, []);
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkPurgeReceipt(t, scenario) {
  const fixture = await startFixture(t);
  const second = scenario === "new-target" ? await startFixture(t) : null;
  const { browser, entrance, folder, source } = fixture;
  const name = "待清理.txt";
  const relative = folder + "/" + name;
  await writeFile(join(source, relative), "discarded fixture contents");
  const { data: { container } } = fixture.cli(source, "commit", relative);
  const { recycle } = fixture.cli(source, "recycle", "move", container.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const form = page.locator("#dialog-form");
  const bulk = scenario === "refresh" || scenario === "empty";
  const label = bulk ? "清空回收站" : "彻底删除";
  const count = scenario === "empty" ? 0 : 1;
  const isAction = (request, action) => request.url().endsWith("/api") && request.postDataJSON()?.action === action;
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("回收站").click();
  await button(name).waitFor();
  await button(label).click();
  await dialog.getByRole("button", { name: label, exact: true }).waitFor();
  if (!count) fixture.cli(source, "recycle", "purge", recycle.recycle_id);
  await form.evaluate(element => {
    const submit = element.onsubmit;
    element.onsubmit = event => { element.completedSubmit = submit(event); };
  });

  const purged = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (!isAction(route.request(), "purge")) return route.continue();
    const response = await route.fetch();
    purged.resolve({ status: response.status(), body: await response.json(), request: route.request().postDataJSON() });
    await release.promise;
    await route.fulfill({ response });
  });
  try {
    await dialog.getByRole("button", { name: label, exact: true }).click();
    const { status, body, request } = await purged.promise;
    assert.deepEqual([status, body.purged, request.id], [count ? 200 : 404, count || undefined, recycle.recycle_id]);
    assert.deepEqual(fixture.cli(source, "recycle", "ls").entries, []);
    if (!bulk) await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    let stale;
    const draft = join(fixture.root, "尚未保存的工作区");
    const directory = dialog.getByRole("textbox", { name: "工作区目录" });
    if (scenario === "moved") {
      await button("文件").click();
      await button("disk0").click();
      await button("资料").click();
      await button("原件.txt").waitFor();
      fixture.cli(source, "mv-folder", "/" + folder, "/disk0/已移走");
      stale = page.waitForResponse(reply => isAction(reply.request(), "list") && reply.status() === 404);
    } else if (scenario === "refresh") {
      await page.route("**/api", route => isAction(route.request(), "recycle_list")
        ? route.fulfill({ status: 502, json: { message: "fixture follow-up list unavailable" } }) : route.fallback());
      stale = page.waitForResponse(reply => isAction(reply.request(), "recycle_list") && reply.status() === 502);
    } else if (second) {
      fixture.cli(source, "login", second.endpoint);
      await button("刷新").click();
      await page.locator("#server").getByText(second.endpoint, { exact: true }).waitFor();
    } else if (!bulk) {
      await button("工作区").click();
      await button("选择工作区").click();
      await directory.fill(draft);
    }
    release.resolve();
    await stale;
    await form.evaluate(element => element.completedSubmit);
    if (scenario === "moved") {
      await page.locator("#crumbs [aria-current=location]").getByText("根目录", { exact: true }).waitFor();
      await button("disk0").waitFor();
    } else if (scenario === "refresh") assert.ok(await button(name).isVisible());
    const notice = page.locator("#notice");
    if (scenario === "new-dialog") {
      assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
      assert.equal(await directory.inputValue(), draft);
    } else await dialog.waitFor({ state: "hidden" });
    if (second || scenario === "new-dialog") assert.ok(await notice.isHidden());
    else await notice.getByText(`已彻底删除 ${count} 项。`, { exact: true }).waitFor();
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
  if (scenario === "refresh") {
    await button("刷新").click();
    await page.getByText("回收站为空。", { exact: true }).waitFor();
  }
}

for (const [scenario, title] of [
  ["moved", "closing a pending purge retains its result after the viewed folder moves"],
  ["refresh", "purge all keeps its result when refreshing the recycle list fails"],
  ["empty", "purge all reports zero after the archive was cleared elsewhere"],
  ["new-target", "a late purge receipt does not report against a new server"],
  ["new-dialog", "a late purge receipt leaves a newer confirmation alone"],
]) test(title, { timeout: 30_000 }, t => checkPurgeReceipt(t, scenario));

for (const [bulk, title] of [
  [false, "single purge keeps its confirmed count after closing the form and reconnecting"],
  [true, "bulk purge keeps its confirmed count and remaining IDs after closing the form and reconnecting"],
]) test(title, { timeout: 40_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "recycle", "move", file.container_id);
  if (bulk) {
    const path = folder + "/另一项.txt";
    await writeFile(join(source, path), "second archive");
    const { data: { container } } = fixture.cli(source, "commit", path);
    fixture.cli(source, "recycle", "move", container.container_id);
  }
  const archives = () => fixture.cli(source, "recycle", "ls").entries.map(entry => entry.recycle.recycle_id);
  const original = archives();
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const dialog = page.getByRole("dialog");
  const button = name => page.getByRole("button", { name, exact: true });
  const label = bulk ? "清空回收站" : "彻底删除";
  await page.goto(entrance.href);
  await button("回收站").click();
  await button(label).click();
  const accepted = Promise.withResolvers(), release = Promise.withResolvers();
  const calls = [];
  await page.route("**/api", async route => {
    const request = route.request().postDataJSON();
    if (request.action !== "purge") return route.continue();
    calls.push(request.id);
    if (calls.length > 1) return route.continue();
    const reply = await route.fetch();
    accepted.resolve([reply.status(), (await reply.json()).purged]);
    await release.promise;
    return route.fulfill({ response: reply });
  });
  try {
    await dialog.getByRole("button", { name: label, exact: true }).click();
    assert.deepEqual(await accepted.promise, [200, 1]);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await fixture.restart("changed-after-purge");
    const rejected = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === (bulk ? "purge" : "recycle_list") && reply.status() === 401);
    release.resolve();
    await rejected;
    await dialog.getByRole("heading", { name: "连接服务器" }).waitFor();
    const message = bulk ? /已彻底删除 1 项，剩余 1 项未确认/ : "已彻底删除 1 项。";
    await page.locator("#notice").getByText(message).waitFor();
    assert.deepEqual(calls, original);
    await fixture.restart("browser-fixture-password");
    fixture.cli(source, "login", fixture.endpoint);
    assert.deepEqual(archives(), original.slice(1));
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("after an empty trailing page bulk purge confirms every current page and preserves later arrivals", { timeout: 60_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, mirror } = fixture;
  await rm(join(mirror, folder, ".zxsignore"));
  await Promise.all(Array.from({ length: 100 }, (_, index) =>
    writeFile(join(mirror, folder, `page-${index}.txt`), "file content")));

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("提交当前目录").click();
  await page.getByText("已提交 100 项。", { exact: true }).waitFor();
  fixture.cli(source, "rmdir", `/${folder}`, "--recursive");

  await button("回收站").click();
  const more = button("加载下一页");
  const purge = page.locator("#purge-all");
  const rows = page.locator("#rows tr");
  await more.waitFor();
  assert.equal(await rows.count(), 100);
  const before = fixture.cli(source, "recycle", "ls", "--limit", "200");
  assert.equal(before.entries.length, 101);
  fixture.cli(source, "recycle", "purge", before.entries[100].recycle.recycle_id);

  const tail = page.waitForResponse(response => {
    if (!response.url().endsWith("/api")) return false;
    const request = response.request().postDataJSON();
    return request.action === "recycle_list" && Boolean(request.filter.cursor);
  });
  await more.click();
  const response = await tail;
  assert.deepEqual((await response.json()).entries, []);
  await more.waitFor({ state: "hidden" });
  assert.equal(await rows.count(), 100);
  assert.ok(await purge.isVisible());

  function archiveAtRoot(name) {
    const { data: { container } } = fixture.cli(source, "commit", "disk0/" + name);
    return fixture.cli(source, "recycle", "move", container.container_id);
  }
  for (const name of ["before.txt", "after.txt"]) await writeFile(join(source, "disk0", name), name);
  archiveAtRoot("before.txt");
  await purge.click();
  const dialog = page.getByRole("dialog");
  await dialog.getByText(/从在线回收盘列出的 101 项/).waitFor();
  const later = archiveAtRoot("after.txt");
  await dialog.getByRole("button", { name: "清空回收站", exact: true }).click();
  await page.getByText("已彻底删除 101 项。", { exact: true }).waitFor();
  assert.equal(await rows.count(), 1);
  assert.ok(await button("after.txt").isVisible());
  assert.deepEqual(fixture.cli(source, "recycle", "ls").entries, [later]);
});

test("bulk purge stops on the first failed deletion and reports confirmed and remaining entries", { timeout: 30_000 }, async t => {
  const deletions = [];
  const fixture = await startFixture(t, { observeServer(request, response) {
    if (request.method !== "DELETE" || !request.url.startsWith("/recycle/")) return;
    deletions.push(request.url.slice("/recycle/".length));
    if (deletions.length === 2) {
      response.writeHead(503, { "content-type": "application/json" });
      response.end(JSON.stringify({ message: "fixture purge unavailable" }));
    }
  } });
  const { source, folder, browser, entrance } = fixture;
  for (const name of ["extra.txt", "last.txt"]) {
    const path = folder + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }
  await fixture.cliAsync(source, "rmdir", "/" + folder, "--recursive");
  const ids = async () => (await fixture.cliAsync(source, "recycle", "ls")).entries.map(entry => entry.recycle.recycle_id);
  const selected = await ids();
  const page = await browser.newPage();
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await page.getByRole("button", { name: "回收站", exact: true }).click();
  await page.locator("#purge-all").click();
  const dialog = page.getByRole("dialog");
  await dialog.getByText(/从在线回收盘列出的 3 项/).waitFor();
  await dialog.getByRole("button", { name: "清空回收站" }).click();
  await dialog.getByText(/已彻底删除 1 项，剩余 2 项未确认/).waitFor();
  assert.deepEqual(deletions, selected.slice(0, 2));
  assert.deepEqual(await ids(), selected.slice(1));
});

test("editing the preparation path invalidates both the old plan and a delayed scan", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const oldDisk = join(root, "old-disk");
  const newDisk = join(root, "new-disk");
  await Promise.all([oldDisk, newDisk].map(path => mkdir(path)));
  await writeFile(join(oldDisk, "old.txt"), "old bytes");
  await writeFile(join(newDisk, "new.txt"), "new bytes");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.goto(entrance.href);
  const input = page.locator("#root");
  const read = page.locator("#read");
  const workspace = page.locator("#workspace");
  await input.fill(oldDisk);
  await read.click();
  await page.getByText("old.txt", { exact: true }).waitFor();
  await input.fill(newDisk);
  assert.ok(!(await workspace.isVisible()));

  let signalScan;
  let releaseScan;
  const pending = new Promise(resolve => { signalScan = resolve; });
  const gate = new Promise(resolve => { releaseScan = resolve; });
  await page.route("**/api", async route => {
    const response = await route.fetch();
    signalScan();
    await gate;
    await route.fulfill({ response });
  });
  try {
    await read.click();
    await pending;
    await input.evaluate((element, path) => {
      element.value = path;
      element.dispatchEvent(new Event("input", { bubbles: true }));
    }, oldDisk);
    releaseScan();
    await page.waitForFunction(() => !document.getElementById("read").disabled);
    assert.equal(await input.inputValue(), oldDisk);
    assert.ok(!(await workspace.isVisible()));
  } finally {
    releaseScan();
    await page.unroute("**/api");
  }

  await input.fill(newDisk);
  await read.click();
  await page.getByText("new.txt", { exact: true }).waitFor();
  await page.locator("#prepare").click();
  assert.equal(basename(await page.locator("#confirm-root").textContent()), "new-disk");
  await page.getByRole("button", { name: "开始准备", exact: true }).click();
  await page.locator("#notice[data-error=false]").getByText(/磁盘已准备/).waitFor();
  assert.equal(await readFile(join(newDisk, "new.txt/v000001/new.txt"), "utf8"), "new bytes");
  assert.equal(await readFile(join(oldDisk, "old.txt"), "utf8"), "old bytes");
  await assert.rejects(readFile(join(oldDisk, ".zxs/disk.toml")), { code: "ENOENT" });
});

test("reading a different empty disk resets the preparation purpose", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const first = join(root, "first");
  const second = join(root, "second");
  await Promise.all([first, second].map(path => mkdir(path)));

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.goto(entrance.href);
  const button = name => page.getByRole("button", { name, exact: true });
  const path = page.getByLabel("磁盘目录", { exact: true });
  const data = page.getByRole("radio", { name: "数据盘", exact: true });
  const prepare = button("准备磁盘");
  await path.fill(first);
  await button("读取目录").click();
  await page.getByText("回收盘", { exact: true }).click();
  await prepare.click();
  assert.equal(await page.locator("#confirm-detail").textContent(), "为此空目录写入回收盘身份。");
  await button("取消").click();

  await path.fill(second);
  await button("读取目录").click();
  await prepare.waitFor();
  assert.ok(await data.isChecked(), "a new empty disk must default to data");
  await prepare.click();
  assert.equal(basename(await page.locator("#confirm-root").textContent()), "second");
  assert.equal(await page.locator("#confirm-detail").textContent(), "为此空目录写入数据盘身份。");
  await button("开始准备").click();
  await page.locator("#notice[data-error=false]").getByText("磁盘已准备。", { exact: true }).waitFor();
  assert.match(await readFile(join(second, ".zxs/disk.toml"), "utf8"), /^kind = "data"$/m);
  await assert.rejects(readFile(join(first, ".zxs/disk.toml")), { code: "ENOENT" });
});

test("Windows preparation accepts a path copied from File Explorer", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const disk = join(root, "data disk");
  const copiedPath = `"${disk}"`;
  await mkdir(disk);
  await writeFile(join(disk, "notes.txt"), "original bytes");

  const page = await browser.newPage({ userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
  await page.goto(entrance.href);
  await page.getByLabel("磁盘目录").fill(copiedPath);
  await page.getByRole("button", { name: "读取目录", exact: true }).click();
  await page.getByText("notes.txt", { exact: true }).waitFor({ timeout: 4_000 });
  await page.getByRole("button", { name: "准备磁盘", exact: true }).click();
  assert.equal(basename(await page.locator("#confirm-root").textContent()), "data disk");
  await page.getByRole("button", { name: "开始准备", exact: true }).click();
  await page.locator("#notice[data-error=false]").getByText(/磁盘已准备/).waitFor();
  assert.equal(await readFile(join(disk, "notes.txt/v000001/notes.txt"), "utf8"), "original bytes");

  const linux = await browser.newPage({ userAgent: "Mozilla/5.0 (X11; Linux x86_64)" });
  await linux.goto(entrance.href);
  await linux.getByLabel("磁盘目录").fill(copiedPath);
  const scan = linux.waitForRequest(request => request.url().endsWith("/api"));
  await linux.getByRole("button", { name: "读取目录", exact: true }).click();
  assert.equal((await scan).postDataJSON().root, copiedPath);
});

test("preparation uses the mount and ZIP selection shown in the confirmation", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const disk = join(root, "source-é-disk"); // ZXS mount names exclude accented Latin letters.
  await mkdir(join(disk, "Docs"), { recursive: true });
  await writeFile(join(disk, ".ZXSIGNORE"), "ordinary file");
  await writeFile(join(disk, "Docs/.zxsignore"), "manifest");
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
  await page.goto(entrance.href);
  await page.getByLabel("磁盘目录").fill(disk);
  await page.getByRole("button", { name: "读取目录" }).click();
  const mount = page.getByLabel("服务端挂载名");
  await mount.waitFor();
  assert.equal(await mount.evaluate(input => input.validity.valueMissing), true);
  await page.getByRole("button", { name: "准备磁盘", exact: true }).click();
  assert.ok(await page.getByRole("dialog").isHidden());

  await mount.fill("disk1");
  await page.getByRole("button", { name: "Docs", exact: true }).click();
  await page.getByText(".zxsignore", { exact: true }).waitFor();
  assert.equal(await page.getByLabel(".zxsignore 的处理方式", { exact: true }).count(), 0);
  await page.getByRole("button", { name: "盘根", exact: true }).click();
  await page.getByLabel(".ZXSIGNORE 的处理方式", { exact: true }).selectOption("bundle");
  assert.ok(await page.getByRole("columnheader", { name: "大小" }).isVisible());
  await page.getByRole("button", { name: "准备磁盘", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "准备磁盘" });
  await dialog.getByText(/disk1.*ZIP 共 1 项/).waitFor();
  await mount.evaluate(input => { input.value = "disk2"; });
  const prepared = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "prepare");
  await dialog.getByRole("button", { name: "开始准备" }).click();
  const response = await prepared;
  assert.equal(response.status(), 200);
  const request = response.request().postDataJSON();
  assert.equal(request.mount_name, "disk1");
  assert.deepEqual(request.bundle, [".ZXSIGNORE"]);
  await page.getByRole("status").getByText(/磁盘已准备/).waitFor();
  assert.equal(await readFile(join(disk, "Docs/.zxsignore/v000001/.zxsignore"), "utf8"), "manifest");
  assert.ok((await stat(join(disk, ".ZXSIGNORE.zip/v000001/.ZXSIGNORE.zip"))).isFile());
});

test("a failed preparation keeps its directory and selection for retry", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const disk = join(root, "disk1");
  await mkdir(join(disk, "Photos"), { recursive: true });
  await writeFile(join(disk, "Photos/image.jpg"), "original");
  const page = await browser.newPage();
  await page.goto(entrance.href);
  await page.getByLabel("磁盘目录").fill(disk);
  await page.getByRole("button", { name: "读取目录" }).click();
  await page.getByRole("button", { name: "Photos", exact: true }).click();
  const choice = page.getByLabel("image.jpg 的处理方式");
  await choice.selectOption("bundle");
  let writes = 0;
  await page.route("**/api", route => {
    if (route.request().postDataJSON().action !== "prepare") return route.continue();
    writes++;
    return route.fulfill({ status: 400, json: { error: "未能准备，原件保留。" } });
  });
  await page.getByRole("button", { name: "准备磁盘", exact: true }).click();
  await page.getByRole("dialog").getByRole("button", { name: "开始准备" }).click();
  await page.getByRole("status").getByText("未能准备，原件保留。").waitFor();
  assert.equal(await choice.inputValue(), "bundle");
  assert.ok(await page.getByRole("navigation", { name: "当前目录" }).getByText("Photos").isVisible());
  assert.equal(writes, 1);
  assert.equal(await readFile(join(disk, "Photos/image.jpg"), "utf8"), "original");
});

test("reading another container starts with renumbering disabled", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const page = await browser.newPage({ userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
  await page.route("**/api", route => {
    const input = route.request().postDataJSON();
    assert.equal(input.action, "version_history");
    assert.equal(input.disk, root);
    return route.fulfill({ json: { container_id: input.container, versions: [2, 3, 4] } });
  });
  await page.goto(entrance.href);
  const panel = page.locator("#prune-panel");
  await panel.getByText("离线裁剪历史版本", { exact: true }).click();
  await panel.getByLabel("数据盘目录", { exact: true }).fill(`"${root}"`);
  const container = panel.getByLabel("盘内容器路径");
  const read = panel.getByRole("button", { name: "读取版本" });
  const renumber = panel.getByRole("checkbox", { name: "从 v1 连续编号" });
  await container.fill("first.txt");
  await read.click();
  await renumber.check();

  await container.fill("second.txt");
  await read.click();
  await renumber.waitFor();
  assert.ok(!(await renumber.isChecked()), "renumbering must be chosen for each container");
});

test("editing the history path discards its delayed read and open confirmation", { timeout: 30_000 }, async t => {
  const { root, browser, entrance } = await startPrepareFixture(t);
  const page = await browser.newPage();
  const started = Promise.withResolvers(), release = Promise.withResolvers();
  const requests = [];
  await page.route("**/api", async route => {
    const input = route.request().postDataJSON();
    const { action, container } = input;
    requests.push(input);
    if (action === "prune") {
      return route.fulfill({ json: { removed: [2], retained: [3] } });
    }
    if (container === "first.txt") {
      started.resolve();
      await release.promise;
    }
    await route.fulfill({ json: { container_id: container, versions: [2, 3] } });
  });
  await page.goto(entrance.href);
  const panel = page.locator("#prune-panel");
  await panel.getByText("离线裁剪历史版本", { exact: true }).click();
  await panel.getByLabel("数据盘目录").fill(root);
  const container = panel.getByLabel("盘内容器路径");
  const editPath = value => container.evaluate((input, value) => {
    input.value = value;
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }, value);
  const read = panel.getByRole("button", { name: "读取版本" });
  await container.fill("first.txt");
  await read.click();
  try {
    await started.promise;
    await editPath("second.txt");
  } finally {
    release.resolve();
  }
  await page.waitForFunction(() => !document.getElementById("prune-panel").inert);
  assert.ok(await page.locator("#prune-form").isHidden());

  await read.click();
  await panel.getByRole("button", { name: "核对裁剪" }).click();
  const dialog = page.getByRole("dialog", { name: "确认裁剪历史版本" });
  await dialog.getByText(/second\.txt/).waitFor();
  await editPath("third.txt");
  assert.equal(await page.locator("#prune-confirm").evaluate(dialog => dialog.open), false);
  assert.ok(await page.locator("#prune-form").isHidden());

  await read.click();
  await panel.getByLabel("首个保留版本").selectOption("3");
  await panel.getByRole("button", { name: "核对裁剪" }).click();
  await dialog.getByRole("button", { name: "确认", exact: true }).click();
  await page.getByRole("status").getByText("已裁剪 1 个旧版本，保留 1 个。").waitFor();
  assert.deepEqual(requests.map(({ action, container }) => [action, container]), [
    ["version_history", "first.txt"],
    ["version_history", "second.txt"],
    ["version_history", "third.txt"],
    ["prune", "third.txt"],
  ]);
  assert.deepEqual(requests.at(-1).expected, { container_id: "third.txt", versions: [2, 3] });
});
