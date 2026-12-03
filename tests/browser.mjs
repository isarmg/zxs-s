import assert from "node:assert/strict";
import { access, chmod, constants, mkdir, readFile, rename, rm, rmdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { startFixture } from "./browser_fixture.mjs";

const fileDetails = (page, name) => page.getByRole("complementary", { name, exact: true });

test("root files can be listed and renamed directly while nested files require recursive listing", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const [file] = fixture.list("/" + fixture.folder);
  await writeFile(join(fixture.source, "root.txt"), "root file");
  const { data: { container } } = fixture.cli(fixture.source, "commit", "root.txt");
  const page = await fixture.browser.newPage();
  await page.goto(fixture.entrance.href);
  await page.locator("#rows").getByRole("button", { name: "disk0", exact: true }).waitFor();
  const result = await page.evaluate(async () => {
    const { api } = await import("/api.js");
    const filter = { folder: "/", limit: 100 };
    const direct = await api("list", { filter });
    const recursive = await api("list", { filter: { ...filter, recursive: true } });
    return { direct: direct.containers, recursive: recursive.containers.map(item => item.container_id) };
  });
  assert.deepEqual(result.direct.map(item => item.container_id), [container.container_id]);
  assert.ok(result.recursive.includes(file.container_id));
  const row = page.getByRole("row").filter({ has: page.getByRole("button", { name: "root.txt", exact: true }) });
  await row.getByRole("button", { name: "移动或重命名文件", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "名称" }).fill("renamed.txt");
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await page.locator("#rows").getByRole("button", { name: "renamed.txt", exact: true }).waitFor();
  assert.deepEqual(fixture.list("/").map(item => [item.container_id, item.name]), [[container.container_id, "renamed.txt"]]);
});

test("workspace submission and restoration show progress and verify file contents", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, data } = await startFixture(t, { slowDownloads: true });
  const contents = Buffer.alloc(6 * 1024 * 1024, 42);
  const name = "传输测试.bin";
  const local = join(mirror, folder, name);
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(local, contents);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const sidebar = page.locator(".sidebar");
  const transfers = sidebar.locator(".transfer");
  const assertSidebarStatus = async (item, aboveConnection = false) => {
    await item.waitFor();
    const fits = await item.evaluate((element, above) => {
      const panel = element.closest(".sidebar");
      const bounds = panel.getBoundingClientRect();
      const connection = panel.querySelector(".connection").getBoundingClientRect();
      const box = element.getBoundingClientRect();
      const center = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
      const besideConnection = above ? box.bottom <= connection.top : box.top >= connection.bottom;
      return box.left >= bounds.left && box.right <= bounds.right &&
        box.top >= bounds.top && box.bottom <= bounds.bottom && besideConnection && element.contains(center);
    }, aboveConnection);
    assert.ok(fits, "Status should be visible on the expected side of the connection");
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").waitFor();
  assert.ok(await button("创建 .zxsignore").isHidden());
  await row("disk0").click();
  await row("资料").waitFor();
  await button("创建 .zxsignore").waitFor();
  await row("资料").click();
  await button("创建 .zxsignore").waitFor();
  const workspaceTools = page.locator(".toolbar #workspace-tools").getByRole("button");
  assert.deepEqual(await workspaceTools.allTextContents(), ["选择工作区", "创建 .zxsignore", "提交当前目录"]);
  assert.ok(await workspaceTools.evaluateAll(controls => controls.every(control => getComputedStyle(control).borderTopWidth === "0px")));
  const submit = page.getByRole("row").filter({ has: button(name) }).getByRole("button", { name: "提交", exact: true });
  assert.equal(await submit.evaluate(control => getComputedStyle(control).borderTopWidth), "0px");
  await submit.click();
  const upload = transfers.filter({ hasText: /上传 100%/ });
  await assertSidebarStatus(upload, true);
  assert.match(await upload.locator("p").first().textContent(), /上传 100%.*\/s/);
  assert.equal(await upload.locator("p").nth(1).textContent(), "6.0 MiB / 6.0 MiB");
  assert.ok(await upload.evaluate(row => [row, row.querySelector("progress")].every(item => {
    const style = getComputedStyle(item);
    return style.borderTopWidth === "0px" && style.boxShadow === "none";
  })));
  await page.emulateMedia({ forcedColors: "active" });
  assert.equal(await upload.getByRole("progressbar").evaluate(bar => getComputedStyle(bar).forcedColorAdjust), "none");
  await page.emulateMedia({ forcedColors: "none" });
  await sidebar.getByText("已提交 v1。", { exact: true }).waitFor();
  await button("提交当前目录").click();
  const clean = sidebar.getByRole("status").filter({ hasText: "没有待提交的变更。" });
  await assertSidebarStatus(clean);
  await clean.getByRole("button", { name: "关闭提示" }).click();
  await clean.waitFor({ state: "hidden" });
  await rm(local);

  await button("文件").click();
  await row("disk0").click();
  await row("资料").click();
  await row(name).click();
  const restore = button("恢复到工作区");
  await restore.waitFor();
  const { width: detailWidth } = await page.locator("#details").boundingBox();
  const { width: sidebarWidth } = await sidebar.boundingBox();
  assert.ok(Math.abs(detailWidth - sidebarWidth) < 1,
    "The desktop navigation and file detail panes should be equally wide");
  assert.equal(await button("检出并打开").count(), 0);
  assert.equal(await button("下载").count(), 0);
  await restore.click();
  await assertSidebarStatus(transfers.filter({ hasText: /下载 [1-9]\d?%.*\/s/ }), true);
  await transfers.filter({ hasText: /下载 100%.*\/s/ }).waitFor();
  await sidebar.getByText(/已恢复 v1 到工作区/).waitFor();
  assert.deepEqual(await readFile(local), contents);

  const payload = join(data, folder, name, "v000001", name);
  await chmod(payload, 0o644);
  await writeFile(payload, Buffer.alloc(contents.length, 43));
  await chmod(payload, 0o444);
  await rm(local);
  const checkout = page.waitForResponse(response =>
    response.url().endsWith("/api") && response.request().postDataJSON().action === "checkout");
  await restore.click();
  await page.getByRole("dialog").getByText(/BLAKE3/).waitFor();
  await assert.rejects(stat(local), { code: "ENOENT" });
  const transfer = (await checkout).request().headers()["x-zxs-transfer"];
  const report = await page.request.get(new URL("/transfer/" + transfer, entrance).href);
  const progress = await report.json();
  assert.ok(progress.transferred < progress.total);
});

test("a successful upload completes while its progress responses are delayed", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, data } = await startFixture(t);
  const name = "短传输.bin";
  const bytes = Buffer.alloc(16 * 1024, 42);
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, folder, name), bytes);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  const submit = page.getByRole("row").filter({ has: button(name) }).getByRole("button", { name: "提交", exact: true });
  const trigger = await submit.elementHandle();
  const final = Promise.withResolvers();
  const gate = Promise.withResolvers();
  let samples = 0;
  await page.route("**/transfer/**", async route => {
    const terminal = ++samples === 2;
    const response = await route.fetch();
    if (terminal) final.resolve(await response.json());
    await gate.promise;
    await route.fulfill({ response });
  });
  try {
    const receipt = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "commit");
    await submit.click();
    assert.equal((await receipt).status(), 200);
    const sample = await final.promise;
    assert.equal(sample.transferred, bytes.length);
    assert.deepEqual(await readFile(join(data, folder, name, "v000001", name)), bytes);
    await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.equal(await row(name).count(), 0);
    await page.locator("#transfers .transfer").waitFor({ state: "detached" });
  } finally {
    gate.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("workspace refresh cannot reopen the submit button for an active upload", { timeout: 30_000 }, async t => {
  const uploading = Promise.withResolvers();
  const release = Promise.withResolvers();
  let hold = false;
  const fixture = await startFixture(t, { async observeServer(request) {
    if (hold && request.method === "POST" && request.url === "/containers") {
      uploading.resolve();
      await release.promise;
    }
  } });
  const { page, submit, name } = await openDraft(fixture);
  try {
    hold = true;
    await submit.click();
    await uploading.promise;
    assert.ok(await submit.isDisabled());
    await page.getByRole("button", { name: "刷新", exact: true }).click();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.ok(await submit.isDisabled());
    release.resolve();
    await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
    assert.equal(await readFile(join(fixture.data, fixture.folder, name, "v000001", name), "utf8"), "local draft");
    assert.ok(await page.getByRole("dialog").isHidden());
  } finally {
    release.resolve();
  }
});

test("a saved draft keeps its success receipt when the follow-up browse fails", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { page, submit, name } = await openDraft(fixture);
  let rejected = false;
  await page.route("**/api", route => {
    if (rejected || route.request().postDataJSON().action !== "browse_workspace") return route.continue();
    rejected = true;
    return route.fulfill({ status: 502, json: { message: "fixture follow-up browse unavailable" } });
  });
  await submit.click();
  await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
  assert.ok(rejected);
  assert.ok(await page.getByRole("dialog").isHidden());
  assert.equal(await readFile(join(fixture.data, fixture.folder, name, "v000001", name), "utf8"), "local draft");
  await page.getByRole("button", { name: "刷新", exact: true }).click();
  await submit.waitFor({ state: "detached" });
});

for (const [outage, title] of [
  [false, "a delayed single-file submission leaves an unrelated paginated history open"],
  [true, "an unrelated list outage cannot reset pagination after a single-file submission"],
]) test(title, { timeout: 30_000 }, async t => {
  const other = "disk0/资";
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === "/" + other) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { folder, source, data } = fixture;
  await mkdir(join(source, other));
  for (const file of ["a.txt", "b.txt", "c.txt"]) {
    const path = other + "/" + file;
    await writeFile(join(source, path), file);
    await fixture.cliAsync(source, "commit", path);
  }
  const { page, submit, name: draft } = await openDraft(fixture);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const history = fileDetails(page, "b.txt");
  const requests = observeApi(page);
  let reviewing = false;
  const accepted = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.route("**/api", async route => {
    const request = route.request().postDataJSON();
    if (request.action === "commit") {
      const response = await route.fetch();
      accepted.resolve([response.status(), await response.json()]);
      await release.promise;
      return route.fulfill({ response });
    }
    if (outage && reviewing && request.action === "list" && request.filter.folder === "/" + other && !request.filter.cursor) {
      return route.fulfill({ status: 502, json: { message: "fixture temporary list outage" } });
    }
    return route.continue();
  });
  try {
    await submit.click();
    const [status, body] = await accepted.promise;
    assert.deepEqual([status, body.outcome, body.data.container.folder, body.data.container.name, body.data.version.version],
      [200, "committed", "/" + folder, draft, 1]);
    assert.equal(await readFile(join(data, folder, draft, "v000001", draft), "utf8"), "local draft");
    await button("文件").click();
    await row("disk0").click();
    await row("资").click();
    await row("a.txt").waitFor();
    const more = button("加载下一页");
    await more.click();
    await row("b.txt").click();
    await history.waitFor();
    const reads = requests("list").length;
    reviewing = true;
    release.resolve();
    await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
    assert.ok(await more.isVisible());
    assert.ok(await history.isVisible());
    assert.equal(requests("list").length, reads);
    assert.equal(await row("b.txt").getAttribute("aria-current"), "true");
    assert.ok(await page.getByRole("dialog").isHidden());
    assert.equal(requests("commit").length, 1);
    await more.click();
    await row("c.txt").waitFor();
    assert.ok(await history.isVisible());
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

for (const [searching, title] of [
  [false, "single-file submission updates an already open ancestor with its new child folder"],
  [true, "single-file submission adds a new match to an already open global search"],
]) test(title, { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror, data } = await startFixture(t);
  const parent = "新建上层目录";
  const inner = "下层目录";
  const relative = "disk0/" + parent + "/" + inner;
  const filename = "唯一计划表.txt";
  await mkdir(join(mirror, relative), { recursive: true });
  await writeFile(join(mirror, relative, filename), "an ordinary first version");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  const requests = observeApi(page);

  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row(parent).click();
  await row(inner).click();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "commit") {
      entered.resolve();
      await release.promise;
    }
    return route.continue();
  });
  try {
    await page.getByRole("row").filter({ has: button(filename) }).getByRole("button", { name: "提交", exact: true }).click();
    await entered.promise;
    await button("文件").click();
    await row("disk0").waitFor();
    const search = page.getByRole("searchbox", { name: "搜索文件名" });
    if (searching) {
      await search.fill("唯一");
      await page.getByText("此处没有文件。", { exact: true }).waitFor();
    } else {
      await row("disk0").click();
      await row("资料").waitFor();
      assert.ok(await row(parent).isHidden());
    }
    const before = requests("list").length;
    release.resolve();
    await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
    assert.equal(requests("list").length, before + 1);
    assert.equal(requests("commit").length, 1);
    if (searching) {
      assert.equal(await search.inputValue(), "唯一");
    } else {
      await row(parent).click();
      await row(inner).click();
    }
    await row(filename).waitFor();
    assert.equal(await readFile(join(data, relative, filename, "v000001", filename), "utf8"), "an ordinary first version");
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function openDraft({ browser, entrance, mirror, folder }) {
  const name = "本地草稿.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, folder, name), "local draft");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  await page.goto(entrance.href);
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  const submit = page.getByRole("row").filter({ has: button(name) })
    .getByRole("button", { name: "提交", exact: true });
  await submit.waitFor();
  return { page, submit, name };
}

test("refresh keeps an active history restore disabled until its download completes", { timeout: 30_000 }, async t => {
  const downloading = Promise.withResolvers();
  const release = Promise.withResolvers();
  let downloads = 0;
  const fixture = await startFixture(t, { async observeServer(request) {
    if (request.method !== "GET" || !request.url.endsWith("/payload")) return;
    ++downloads;
    downloading.resolve();
    await release.promise;
  } });
  const { browser, entrance, folder, mirror, source } = fixture;
  const name = "原件.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const detailsPanel = fileDetails(page, name);
  const restore = detailsPanel.locator(".version").filter({ has: page.getByText("v1", { exact: true }) })
    .getByRole("button", { name: "恢复到工作区", exact: true });
  const requests = observeApi(page);

  try {
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await button("disk0").click();
    await button("资料").click();
    await button(name).click();
    const completed = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "checkout");
    await restore.click();
    await downloading.promise;
    assert.ok(await restore.isDisabled());
    await page.locator("#transfers .transfer").waitFor();
    const lists = requests("list").length;
    const details = requests("detail").length;

    await button("刷新").click();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.ok(await restore.isDisabled());
    assert.equal(requests("list").length, lists + 1);
    assert.equal(requests("detail").length, details);

    await writeFile(join(source, folder, name), "new version from another client");
    await fixture.cliAsync(source, "commit", folder + "/" + name);
    await button("刷新").click();
    await detailsPanel.getByText("v2", { exact: true }).waitFor();
    assert.ok(await restore.isDisabled(), "refresh re-enables a restore already in progress");

    release.resolve();
    assert.equal((await completed).status(), 200);
    await page.locator("#notice").getByText(/已恢复 v1 到工作区/).waitFor();
    await restore.locator("xpath=self::button[not(@disabled)]").waitFor();
    assert.equal(requests("checkout").length, 1);
    assert.equal(downloads, 1);
    assert.equal(await readFile(join(mirror, folder, name), "utf8"), "published content");
    assert.ok(await page.getByRole("dialog").isHidden());
  } finally {
    release.resolve();
  }
});

test("desktop actions wait for the session target without waiting for the first file listing", { timeout: 30_000 }, async t => {
  const { browser, entrance, endpoint } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const navigation = page.locator('button[data-view="workspace"]');
  const requests = observeApi(page);
  const session = Promise.withResolvers(), files = Promise.withResolvers();
  const releaseSession = Promise.withResolvers(), releaseFiles = Promise.withResolvers();
  await page.route("**/api", async route => {
    const { action } = route.request().postDataJSON();
    if (action !== "session" && action !== "list") return route.continue();
    const response = await route.fetch();
    if (action === "session") {
      session.resolve(await response.json());
      await releaseSession.promise;
    } else {
      files.resolve(response.status());
      await releaseFiles.promise;
    }
    await route.fulfill({ response });
  });
  try {
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    const info = await session.promise;
    assert.equal(info.server, endpoint);
    assert.ok(info.target);
    const { x, y, width, height } = await navigation.boundingBox();
    await page.mouse.click(x + width / 2, y + height / 2);
    assert.equal(await navigation.getAttribute("aria-current"), null);
    assert.deepEqual(requests("browse_workspace"), []);
    await page.keyboard.press("Tab");
    assert.ok(await page.evaluate(() => !document.activeElement.closest(".shell")));

    releaseSession.resolve();
    assert.equal(await files.promise, 200);
    const browse = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "browse_workspace");
    await button("工作区").click();
    const response = await browse;
    assert.equal(response.status(), 200);
    assert.equal(await response.request().headerValue("x-zxs-target"), info.target);
    await button("disk0").waitFor();
    const remote = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "list");
    releaseFiles.resolve();
    await (await remote).finished();
    await page.evaluate(() => new Promise(requestAnimationFrame));
    assert.equal(await navigation.getAttribute("aria-current"), "page");
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "mirror");
    assert.deepEqual(requests("browse_workspace"), [{ action: "browse_workspace", directory: "." }]);
    assert.ok(await page.getByRole("dialog").isHidden());
  } finally {
    releaseSession.resolve();
    releaseFiles.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

for (const change of ["workspace", "connection"]) {
  test(`returning to the same ${change} keeps retired tag drafts from writing`, { timeout: 30_000 }, async t => {
    const fixture = await startFixture(t);
    const { browser, entrance, endpoint, source, mirror, folder } = fixture;
    const [file] = fixture.list("/" + folder);
    const context = await browser.newContext();
    context.setDefaultTimeout(8_000);
    const page = await context.newPage();
    const peer = await context.newPage();
    const button = (tab, name) => tab.getByRole("button", { name, exact: true });
    await page.goto(entrance.href);
    await button(page, "disk0").click();
    await button(page, "资料").click();
    await button(page, file.name).click();
    await button(page, "添加标签").click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("textbox", { name: "标签，用逗号分隔" }).fill("旧草稿");
    await peer.goto(entrance.origin);
    await button(peer, "disk0").waitFor();
    if (change === "workspace") {
      await button(peer, "工作区").click();
      for (const path of [source, mirror]) {
        await button(peer, "选择工作区").click();
        await peer.getByRole("textbox", { name: "工作区目录" }).fill(path);
        await button(peer, "保存").click();
        await peer.locator("#crumbs [aria-current=location]").getByText(path === mirror ? "mirror" : "source", { exact: true }).waitFor();
      }
    } else {
      await button(peer, "断开连接").click();
      await peer.getByRole("dialog").getByRole("button", { name: "断开连接" }).click();
      await button(peer, "连接服务器").click();
      await peer.getByRole("textbox", { name: "服务器地址" }).fill(endpoint);
      await peer.getByLabel("口令").fill("browser-fixture-password");
      await button(peer, "登录").click();
      await button(peer, "disk0").waitFor();
    }
    const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "patch");
    await dialog.getByRole("button", { name: "保存" }).click();
    assert.equal((await response).status(), 409);
    await dialog.getByRole("alert").getByText(/工作区或服务器已切换/).waitFor();
    assert.deepEqual(fixture.list("/" + folder)[0].tags, []);
  });
}

test("directory sync stays hidden while a global file filter is pending", { timeout: 30_000 }, async t => {
  const { browser, entrance } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.goto(entrance.href);
  await page.getByRole("button", { name: "disk0", exact: true }).click();
  const sync = page.getByRole("button", { name: "同步此目录" });
  await sync.waitFor();
  const { response, release } = await holdApiResponse(page, request => request.filter?.q === "原件");
  try {
    await page.locator("#search").fill("原件");
    await response;
    assert.ok(await sync.isHidden());
    release();
    await page.getByRole("button", { name: "原件.txt" }).waitFor();
    assert.ok(await sync.isHidden());
    await page.locator("#search").fill("");
    await page.getByRole("button", { name: "资料" }).waitFor();
    assert.ok(await sync.isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("desktop can refresh after the initial session read fails", { timeout: 30_000 }, async t => {
  const { browser, entrance, endpoint } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  let rejected = false;
  await page.route("**/api", route => {
    if (rejected || route.request().postDataJSON().action !== "session") return route.continue();
    rejected = true;
    return route.fulfill({ status: 502, json: { message: "fixture initial session unavailable" } });
  });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("alert").getByText("fixture initial session unavailable").waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await page.getByRole("button", { name: "刷新", exact: true }).click();
  await page.locator("#rows").getByRole("button", { name: "disk0", exact: true }).waitFor();
  assert.equal(await page.locator("#server").textContent(), endpoint);
  assert.ok(await dialog.isHidden());
});

test("desktop removes page titles and shows only version history in file details", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const archive = "压缩包.zip";
  const files = ["图片.png", "视频.mp4", "音频.aac", archive];
  await rm(join(mirror, folder, ".zxsignore"));
  for (const name of files) {
    const contents = name === archive ? Buffer.from("UEsFBgAAAAAAAAAAAAAAAAAAAAAAAA==", "base64") : `original ${name}`;
    await writeFile(join(source, folder, name), contents);
    fixture.cli(source, "commit", `${folder}/${name}`);
  }
  await writeFile(join(source, folder, files[0]), "second version");
  fixture.cli(source, "commit", `${folder}/${files[0]}`);

  const page = await browser.newPage();
  await page.setViewportSize({ width: 1024, height: 760 });
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const listText = page.locator(".workspace :is(.crumb, .top button, .toolbar input, .toolbar kbd, .toolbar .ghost, .count, th, td.meta, .file-link, .badge)");
  const assertUniformText = async () => {
    const sizes = await listText.evaluateAll(nodes => [...new Set(nodes.map(node => parseFloat(getComputedStyle(node).fontSize)))]);
    assert.ok(sizes.length > 0 && sizes.every(size => size >= 11 && size <= 15),
      `Expected compact list typography in [11px, 15px], got ${sizes.join(", ")}`);
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  for (const name of ["工作区", "回收站", "文件"]) {
    await button(name).click();
    await page.getByRole("table", { name, exact: true }).waitFor();
    assert.equal(await page.locator("h1, #title").count(), 0);
    await assertUniformText();
  }
  await button("disk0").click();
  await button("资料").click();

  await button("原件.txt").waitFor();
  await assertUniformText();

  const workspace = page.locator(".workspace");
  const { width: fullWidth } = await workspace.boundingBox();
  for (const name of [...files, "原件.txt"]) {
    await button(name).click();
    const detail = fileDetails(page, name);
    await detail.getByRole("heading", { name: "历史版本", level: 2, exact: true }).waitFor();
    assert.equal(await detail.locator("#detail-name").count(), 0);
    assert.deepEqual(await detail.getByRole("heading").allTextContents(), ["历史版本"]);
    assert.equal(await detail.getByText(name, { exact: true }).count(), 0);
    assert.equal(await detail.getByText(`/${folder}`, { exact: true }).count(), 0);
    assert.equal(await detail.getByRole("button", { name: "添加标签", exact: true }).count(), 0);
    assert.equal(await detail.getByRole("button", { name: "预览原件", exact: true }).count(), 0);
    assert.equal(await detail.locator("img, video, audio, object, embed").count(), 0);
    const history = detail.locator("#detail-content");
    const versions = name === files[0] ? ["v2", "v1"] : ["v1"];
    assert.equal(await history.locator(":scope > ol").count(), 1);
    assert.equal(await history.getByRole("button", { name: "裁剪历史", exact: true }).count(), versions.length > 1 ? 1 : 0);
    assert.deepEqual(await history.locator(".version-meta > .badge:first-child").allTextContents(), versions);
    const restore = history.locator(".version-summary").getByRole("button", { name: "恢复到工作区", exact: true });
    assert.equal(await history.getByRole("button").count(), versions.length + Number(versions.length > 1));
    assert.equal(await restore.locator("svg").count(), versions.length);
    assert.equal(await history.locator(".version-summary > .current-version + button").count(), 1);
    if (name !== files[0]) continue;
    await restore.last().click();
    await page.getByText(/已恢复 v1 到工作区/).waitFor();
    assert.equal(await readFile(join(mirror, folder, name), "utf8"), `original ${name}`);
  }
  const detail = fileDetails(page, "原件.txt");
  const left = await page.locator(".sidebar").boundingBox();
  const middle = await workspace.boundingBox();
  const right = await detail.boundingBox();
  assert.ok(Math.abs(right.width - left.width) < 1);
  assert.ok(right.x >= middle.x + middle.width && middle.width < fullWidth);
  await button("关闭详情").click();
  await detail.waitFor({ state: "hidden" });
  assert.equal((await workspace.boundingBox()).width, fullWidth);
  assert.ok(await button("原件.txt").evaluate(row => row === document.activeElement));
});

test("the next file page replaces a renamed container without duplicating it", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, mirror } = fixture;
  await rm(join(mirror, folder, ".zxsignore"));
  await Promise.all(Array.from({ length: 101 }, (_, index) => {
    const name = "plan-" + String(index).padStart(3, "0") + ".txt";
    return writeFile(join(mirror, folder, name), "file contents");
  }));
  fixture.cli(source, "mkdir", `/${folder}/分页目录`);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const rows = page.locator("#rows tr");
  async function openFolder(view) {
    await button(view).click();
    await button("disk0").click();
    await button("资料").click();
  }
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await openFolder("工作区");
  await button("提交当前目录").click();
  await page.getByText("已提交 101 项。", { exact: true }).waitFor();
  await openFolder("文件");
  const more = button("加载下一页");
  await more.waitFor();
  assert.equal(await rows.count(), 101);
  await button("分页目录").waitFor();

  const original = "plan-000.txt";
  const renamed = "renamed-plan.txt";
  const id = await rows.filter({ has: button(original) }).getAttribute("data-row-key");
  await button(original).click();
  await fileDetails(page, original).waitFor();
  fixture.cli(source, "patch", id, "--name", renamed);

  const { response, release } = await holdApiResponse(page, request => request.action === "list" && request.filter.cursor);
  try {
    await more.click();
    assert.equal(await response, 200);
    const unchanged = await button("plan-001.txt").elementHandle();
    await unchanged.focus();
    release();
    await button(renamed).waitFor();
    assert.equal(await page.locator(`#rows tr[data-row-key="${id}"]`).count(), 1);
    assert.equal(await button(original).count(), 0);
    assert.equal(await button(renamed).getAttribute("aria-current"), "true");
    assert.equal(await rows.count(), 103);
    assert.equal(await button("分页目录").count(), 1);
    assert.deepEqual((await rows.locator(".file-link").allTextContents()).slice(-3),
      ["plan-100.txt", renamed, "原件.txt"]);
    assert.ok(await unchanged.evaluate(node => node.isConnected && node === document.activeElement));
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

function observeApi(page) {
  const requests = [];
  page.on("request", request => {
    if (request.url().endsWith("/api")) requests.push(request.postDataJSON());
  });
  return action => requests.filter(request => request.action === action);
}

test("a failed first access request can be retried with reload", { timeout: 30_000 }, async t => {
  const { browser, entrance } = await startFixture(t);
  const page = await browser.newPage();
  await page.route("**/access", route => route.abort(), { times: 1 });
  await page.goto(entrance.href);
  await page.getByRole("dialog").waitFor();
  assert.equal(new URL(page.url()).hash, entrance.hash);
  await page.reload();
  await page.locator("#rows").getByRole("button", { name: "disk0" }).waitFor();
  assert.equal(new URL(page.url()).hash, "");
  const reused = await page.request.post(new URL("/access", entrance).href,
    { headers: { origin: entrance.origin }, data: { token: entrance.hash.slice(1) } });
  assert.equal(reused.status(), 401);
});

test("browsing and switching workspaces finish during a checkout pinned to its original root", { timeout: 30_000 }, async t => {
  const downloading = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { browser, root, entrance, folder, mirror } = await startFixture(t, { async observeServer(request) {
    if (request.method === "GET" && request.url.endsWith("/payload")) {
      downloading.resolve();
      await release.promise;
    }
  } });
  const name = "原件.txt";
  const other = join(root, "空工作区");
  await mkdir(other);
  await rm(join(mirror, folder, ".zxsignore"));
  const context = await browser.newContext();
  context.setDefaultTimeout(5_000);
  const first = await context.newPage(), second = await context.newPage();
  const button = (page, name) => page.getByRole("button", { name, exact: true });
  try {
    await first.goto(entrance.href);
    await button(first, "disk0").click();
    await button(first, "资料").click();
    await button(first, name).click();
    await fileDetails(first, name).getByRole("button", { name: "恢复到工作区" }).click();
    await downloading.promise;
    await second.goto(entrance.origin);
    await button(second, "工作区").click();
    await second.locator("#rows").getByRole("button", { name: "disk0" }).waitFor();
    await button(second, "选择工作区").click();
    await second.getByRole("textbox", { name: "工作区目录" }).fill(other);
    await button(second, "保存").click();
    await button(second, "空工作区").waitFor();
    const completed = first.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "checkout");
    release.resolve();
    assert.equal((await completed).status(), 200);
    assert.equal(await readFile(join(mirror, folder, name), "utf8"), "published content");
    await assert.rejects(stat(join(other, folder, name)), { code: "ENOENT" });
  } finally {
    release.resolve();
  }
});

test("a workspace switch stops submission from a stale tab", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const other = join(root, "第二个工作区");
  const path = folder + "/同名.txt";
  const name = "同名.txt";
  await mkdir(join(other, folder), { recursive: true });
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, path), "first workspace");
  await writeFile(join(other, path), "second workspace");

  const context = await browser.newContext();
  context.setDefaultTimeout(8_000);
  const first = await context.newPage();
  const second = await context.newPage();
  const button = (page, name) => page.getByRole("button", { name, exact: true });
  await first.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button(first, "工作区").click();
  await button(first, "disk0").click();
  await button(first, "资料").click();
  const submit = first.getByRole("row").filter({ has: button(first, name) })
    .getByRole("button", { name: "提交", exact: true });
  await submit.waitFor();

  await second.goto(entrance.origin, { waitUntil: "domcontentloaded" });
  await button(second, "工作区").click();
  await button(second, "选择工作区").click();
  await second.getByRole("textbox", { name: "工作区目录" }).fill(other);
  await button(second, "保存").click();
  await button(second, "第二个工作区").waitFor();

  await submit.click();
  await first.getByRole("dialog").getByText(/工作区或服务器已切换/).waitFor();
  assert.ok(!fixture.list("/" + folder).some(item => item.name === name));
  assert.equal(await readFile(join(mirror, path), "utf8"), "first workspace");
  assert.equal(await readFile(join(other, path), "utf8"), "second workspace");
  await first.getByRole("dialog").getByRole("button", { name: "关闭", exact: true }).click();
  await first.locator("#refresh").click();
  await button(first, "第二个工作区").waitFor();
});

test("a late refresh cannot replace a newly selected workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, root } = await startFixture(t);
  const name = "新工作区";
  const workspace = join(root, name);
  await mkdir(workspace);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await crumb("mirror").waitFor();

  const requests = observeApi(page);
  const { response, release } = await holdApiResponse(page,
    ({ action }) => action === "session", result => result.json());
  try {
    await page.locator("#refresh").click();
    assert.equal((await response).workspace_name, "mirror");
    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill(workspace);
    await button("保存").click();
    await crumb(name).waitFor();
    await dialog.waitFor({ state: "hidden" });
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    const browses = requests("browse_workspace").length;

    release();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.ok(await crumb(name).isVisible());
    assert.ok(await dialog.isHidden());
    assert.equal(requests("browse_workspace").length, browses);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("refresh keeps the current workspace directory after a connection change", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const draft = "仅在本地.txt";
  const local = join(mirror, folder, draft);
  const content = "ordinary workspace content";
  const other = "另一个工作区";
  const otherPath = join(root, other);
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(local, content);
  await mkdir(otherPath);

  const context = await browser.newContext();
  context.setDefaultTimeout(8_000);
  const workbench = await context.newPage();
  const peer = await context.newPage();
  const button = (page, name) => page.getByRole("button", { name, exact: true });
  const current = page => page.locator("#crumbs [aria-current=location]");
  const dialog = peer.getByRole("dialog");
  await workbench.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button(workbench, "disk0").waitFor();
  await button(workbench, "工作区").click();
  await button(workbench, "disk0").click();
  await button(workbench, "资料").click();
  await button(workbench, draft).waitFor();
  const requests = observeApi(workbench);

  await peer.goto(entrance.origin, { waitUntil: "domcontentloaded" });
  await button(peer, "断开连接").click();
  await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
  await button(peer, "连接服务器").waitFor();

  const ready = workbench.locator("#table:not([aria-busy])");
  const browse = await holdApiResponse(workbench, ({ action, directory }) => action === "browse_workspace" && directory === folder,
    async reply => [reply.status(), (await reply.json()).entries.some(entry => entry.path === folder + "/" + draft)]);
  try {
    await button(workbench, "刷新").click();
    await button(workbench, "连接服务器").waitFor();
    assert.deepEqual(await browse.response, [200, true]);
    assert.equal(await workbench.locator("#table").getAttribute("aria-busy"), "true");
    browse.release();
    await ready.waitFor();
    await workbench.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.equal(await current(workbench).textContent(), "资料");
    assert.ok(await button(workbench, draft).isVisible());
    assert.deepEqual(requests("browse_workspace").map(request => request.directory), [folder]);
  } finally {
    browse.release();
    await workbench.unrouteAll({ behavior: "wait" });
  }

  await button(peer, "工作区").click();
  await button(peer, "选择工作区").click();
  await dialog.getByRole("textbox", { name: "工作区目录" }).fill(otherPath);
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await button(peer, other).waitFor();
  const newBrowse = workbench.waitForResponse(reply => {
    if (!reply.url().endsWith("/api")) return false;
    const { action, directory } = reply.request().postDataJSON();
    return action === "browse_workspace" && directory === ".";
  });
  await button(workbench, "刷新").click();
  await button(workbench, other).waitFor();
  assert.equal((await newBrowse).status(), 200);
  await ready.waitFor();
  await workbench.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
  assert.equal(await current(workbench).textContent(), other);
  assert.ok(await button(workbench, draft).isHidden());
  assert.deepEqual(requests("browse_workspace").map(request => request.directory), [folder, "."]);
  assert.equal(await readFile(local, "utf8"), content);
});

async function checkWorkspacePendingDirectory(t, bundled, retry = false) {
  const { browser, entrance, root } = await startFixture(t);
  const workspace = "刚打开的工作区";
  const folder = "待分类目录" + (bundled ? ".zip" : "");
  const local = join(root, workspace, "disk0", folder);
  const document = "本地稿件.txt";
  await mkdir(local, { recursive: true });
  await writeFile(join(local, document), "normal workspace draft");
  if (bundled) await writeFile(join(local, ".zxsignore"), "# existing bundle\n");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("选择工作区").click();
  await dialog.getByRole("textbox", { name: "工作区目录" }).fill(join(root, workspace));
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await button(workspace).waitFor();
  await row("disk0").click();
  await row(folder).waitFor();
  const requests = observeApi(page);
  const browsingFolder = request => request.action === "browse_workspace" && request.directory === "disk0/" + folder;
  const { response, release } = await holdApiResponse(page, browsingFolder,
    async reply => ({ status: reply.status(), mode: (await reply.json()).mode }));
  const noScopedActions = async () => {
    assert.ok(await button("提交当前目录").isHidden());
    assert.ok(await button("提交目录包").isHidden());
    assert.ok(await button("创建 .zxsignore").isHidden());
  };
  try {
    if (retry) {
      let reject = true;
      await page.route("**/api", route => {
        if (!reject || !browsingFolder(route.request().postDataJSON())) return route.fallback();
        reject = false;
        return route.fulfill({ status: 502, json: { message: "fixture browse unavailable" } });
      });
      await row(folder).click();
      await dialog.getByRole("alert").getByText("fixture browse unavailable").waitFor();
      await dialog.getByRole("button", { name: "关闭", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
      assert.ok(await page.locator("#table").getAttribute("aria-busy") === null);
      await noScopedActions();
      await button("选择工作区").waitFor();
      await button("刷新").click();
    } else await row(folder).click();
    assert.deepEqual(await response, { status: 200, mode: bundled ? "bundle" : "changes" });
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), folder);
    assert.ok(await page.locator("#table").getAttribute("aria-busy"));
    await noScopedActions();
    await button("选择工作区").waitFor();

    release();
    await row(document).waitFor();
    await button(bundled ? "提交目录包" : "提交当前目录").waitFor();
    assert.equal(await button("创建 .zxsignore").isVisible(), !bundled);
    if (bundled) {
      await button("提交目录包").click();
      await dialog.getByRole("heading", { name: "提交目录包", exact: true }).waitFor();
      await dialog.getByText("disk0/" + folder, { exact: true }).waitFor();
      await dialog.getByRole("button", { name: "取消", exact: true }).click();
    }
    assert.deepEqual(requests("commit_directory"), []);
    assert.deepEqual(requests("init_bundle"), []);
    assert.equal(await readFile(join(local, document), "utf8"), "normal workspace draft");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a freshly selected marked directory offers no ordinary submission while browsing", { timeout: 30_000 },
  t => checkWorkspacePendingDirectory(t, true));
test("a freshly selected plain directory offers submission only after browsing", { timeout: 30_000 },
  t => checkWorkspacePendingDirectory(t, false));
test("a failed first workspace browse waits for a successful retry to offer submission", { timeout: 30_000 },
  t => checkWorkspacePendingDirectory(t, true, true));

test("a late workspace selection cannot replace a newer confirmed workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, root } = await startFixture(t);
  const older = "第一次切换";
  const newer = "第二次切换";
  const file = "仅在新工作区.txt";
  const olderPath = join(root, older);
  const newerPath = join(root, newer);
  await mkdir(olderPath);
  await mkdir(newerPath);
  await writeFile(join(newerPath, file), "new workspace draft");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  const row = page.locator("#rows").getByRole("button", { name: file, exact: true });
  const dialog = page.getByRole("dialog");
  const path = dialog.getByRole("textbox", { name: "工作区目录" });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await crumb("mirror").waitFor();

  const requests = observeApi(page);
  const { response, release } = await holdApiResponse(page,
    ({ action, path }) => action === "select_workspace" && path === olderPath, result => result.json());
  try {
    await button("选择工作区").click();
    await path.fill(olderPath);
    const finish = await watchDialogSubmit(page);
    await button("保存").click();
    assert.equal((await response).workspace_name, older);
    await button("关闭").click();
    await button("刷新").click();
    await crumb(older).waitFor();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));

    await button("选择工作区").click();
    await path.fill(newerPath);
    await button("保存").click();
    await crumb(newer).waitFor();
    await dialog.waitFor({ state: "hidden" });
    await page.getByRole("searchbox", { name: "搜索文件名" }).fill(file);
    await row.waitFor();
    const browses = requests("browse_workspace").length;

    release();
    await finish();
    assert.ok(await crumb(newer).isVisible());
    assert.ok(await row.isVisible());
    assert.ok(await dialog.isHidden());
    assert.equal(requests("browse_workspace").length, browses);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("closing a pending save of the current workspace keeps the newer navigation", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror } = await startFixture(t);
  const draft = "正在编辑.md";
  const text = "this draft remains local";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, folder, draft), text);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const dialog = page.getByRole("dialog");
  const current = page.locator("#crumbs [aria-current=location]");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").waitFor();

  const { response, release } = await holdApiResponse(page, ({ action }) => action === "select_workspace",
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    await button("选择工作区").click();
    assert.equal(await dialog.getByRole("textbox", { name: "工作区目录" }).inputValue(), mirror);
    const finish = await watchDialogSubmit(page);
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const saved = await response;
    assert.equal(saved.status, 200);
    assert.equal(saved.body.workspace, mirror);
    await page.locator("#dialog-cancel").click();
    await dialog.waitFor({ state: "hidden" });

    await row("disk0").click();
    await row("资料").click();
    await row(draft).waitFor();
    await search.fill(draft);
    await page.waitForFunction(() => document.getElementById("table").dataset.view === "bundle");
    await row(draft).waitFor();
    const browses = requests("browse_workspace").length;

    release();
    await finish();
    assert.equal(await current.textContent(), "资料");
    assert.equal(await search.inputValue(), draft);
    assert.equal(requests("browse_workspace").length, browses);
    assert.ok(await row(draft).isVisible());
    assert.ok(await dialog.isHidden());
    assert.equal(await readFile(join(mirror, folder, draft), "utf8"), text);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("refresh updates the selected version and closes details for moved or recycled files", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const name = "原件.txt";
  const details = page.locator("#details");
  const current = details.locator(".version[data-current=true]");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(name).click();
  await current.getByText("v1", { exact: true }).waitFor();

  await fixture.updateOriginal("updated version");
  await page.locator("#refresh").click();
  await current.getByText("v2", { exact: true }).waitFor();
  await current.getByRole("button", { name: "恢复到工作区", exact: true }).click();
  await page.getByText(/已恢复 v2 到工作区/).waitFor();
  assert.equal(await readFile(join(mirror, folder, name), "utf8"), "updated version");

  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "patch", file.container_id, "--folder", "/disk0/已移动");
  await page.locator("#refresh").click();
  await button(name).waitFor({ state: "hidden" });
  await details.waitFor({ state: "hidden" });
  assert.equal(await button("添加标签").isDisabled(), true);

  await page.getByRole("navigation", { name: "当前路径" }).getByRole("button", { name: "disk0", exact: true }).click();
  await button("已移动").click();
  await button(name).click();
  await current.getByText("v2", { exact: true }).waitFor();
  fixture.cli(mirror, "recycle", "move", file.container_id);
  await page.locator("#refresh").click();
  await details.waitFor({ state: "hidden" });
  assert.ok(await page.getByRole("dialog").isHidden());
});

test("refresh preserves the selected file when loading its new history temporarily fails", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance } = fixture;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const name = "原件.txt";
  const button = name => page.getByRole("button", { name, exact: true });
  const file = page.locator("#rows").getByRole("button", { name, exact: true });
  const row = page.getByRole("row").filter({ has: button(name) });
  const history = fileDetails(page, name);
  const current = history.locator(".version[data-current=true]");
  const dialog = page.getByRole("dialog");
  const message = "fixture current history temporarily unavailable";
  const refresh = button("刷新");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await file.click();
  await current.getByText("v1", { exact: true }).waitFor();

  await fixture.updateOriginal("new published version");
  let rejectDetail = true;
  await page.route("**/api", route => {
    if (!rejectDetail || route.request().postDataJSON().action !== "detail") return route.continue();
    rejectDetail = false;
    return route.fulfill({ status: 502, json: { message } });
  });

  await refresh.click();
  await row.getByText("v2", { exact: true }).waitFor();
  await page.waitForFunction(() => !document.getElementById("refresh").disabled);
  assert.equal(rejectDetail, false);
  assert.equal(await file.getAttribute("aria-current"), "true");
  assert.ok(await page.locator("#details").isHidden(), "do not leave stale version actions available");
  await dialog.getByRole("alert").getByText(message).waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });

  await refresh.click();
  await current.getByText("v2", { exact: true }).waitFor();
  assert.equal(await file.getAttribute("aria-current"), "true");
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  assert.ok(await dialog.isHidden());
});

test("opening a stale file row refreshes the listing after a move or recycle", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = button(file.name);
  const details = fileDetails(page, file.name);
  const requests = observeApi(page);

  async function openDetails() {
    await row.waitFor();
    const listCount = requests("list").length;
    await row.click();
    await details.getByText("v1", { exact: true }).waitFor();
    assert.equal(requests("list").length, listCount);
  }

  async function openStaleRow(status) {
    const listCount = requests("list").length;
    const trigger = await row.elementHandle();
    const detail = page.waitForResponse(response => response.url().endsWith("/api") &&
      response.request().postDataJSON().action === "detail");
    await row.click();
    assert.equal((await detail).status(), status);
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.ok(await row.isHidden());
    assert.ok(await details.isHidden());
    assert.ok(await page.getByRole("dialog").isHidden());
    assert.equal(requests("list").length, listCount + 1);
  }

  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await openDetails();
  fixture.cli(source, "patch", file.container_id, "--folder", "/disk0/已移动");
  await openStaleRow(200);

  await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
  await button("已移动").click();
  await openDetails();
  await button("关闭详情").click();
  fixture.cli(source, "recycle", "move", file.container_id);
  await openStaleRow(404);
});

async function checkStaleFilesMutation(t, editing) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const retained = "保留的另一文件.txt";
  const draft = "未保存的文件名.txt";
  await writeFile(join(source, folder, retained), "should remain published");
  const { data: { container } } = fixture.cli(source, "commit", `${folder}/${retained}`);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const history = fileDetails(page, file.name);
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await history.waitFor();
  const label = editing ? "移动或重命名文件" : "移入回收站";
  const action = editing ? "patch" : "recycle";
  await row(file.name).getByRole("button", { name: label, exact: true }).click();
  const filename = dialog.getByRole("textbox", { name: "名称", exact: true });
  if (editing) await filename.fill(draft);
  fixture.cli(source, "recycle", "move", file.container_id);

  const listings = requests("list").length;
  const rejected = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === action);
  await dialog.getByRole("button", { name: editing ? "保存" : label, exact: true }).click();
  assert.equal((await rejected).status(), 404);
  await dialog.getByRole("alert").getByText(/container not found/).waitFor();
  assert.ok(await page.locator("#notice").isHidden());
  if (editing) assert.equal(await filename.inputValue(), draft);
  await dialog.getByRole("button", { name: editing ? "取消" : "关闭", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });

  assert.ok(await row(file.name).isHidden());
  assert.ok(await history.isHidden());
  assert.ok(await row(retained).isVisible());
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  assert.deepEqual(requests("list").slice(listings).map(item => item.filter.folder), ["/" + folder]);
  assert.equal(requests(action).length, 1);
  assert.deepEqual(fixture.list("/" + folder).map(item => item.container_id), [container.container_id]);
  assert.deepEqual(fixture.cli(source, "recycle", "ls").entries.map(item => item.container.container_id), [file.container_id]);
}

test("stale file recycle refreshes the Files list and keeps the original warning", { timeout: 30_000 },
  t => checkStaleFilesMutation(t, false));
test("stale file rename refreshes the Files list and keeps the user's draft", { timeout: 30_000 },
  t => checkStaleFilesMutation(t, true));

test("rename uses the displayed path and CLI reads the baseline for implicit edits", { timeout: 30_000 }, async t => {
  const traffic = [];
  const fixture = await startFixture(t, { observeServer(request) {
    if (request.url.startsWith("/containers")) traffic.push(request.method + " " + request.url);
  } });
  const { browser, entrance, folder, mirror } = fixture;
  const { containers: [file] } = await fixture.cliAsync(mirror, "ls", "/" + folder);
  const id = file.container_id, oldPath = file.folder + "/" + file.name;
  const change = (...args) => fixture.cliAsync(mirror, "patch", id, ...args);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href);
  await button("disk0").click();
  await button("资料").click();
  await button("移动或重命名文件").click();
  const draft = "待保存.txt", newer = "其他人已改名.txt";
  const name = dialog.getByRole("textbox", { name: "名称" });
  await name.fill(draft);

  const patch = "PATCH /containers/" + id;
  traffic.length = 0;
  await change("--name", newer);
  assert.deepEqual(traffic.splice(0), ["GET /containers?ids=" + id, patch]);
  const reply = page.waitForResponse(result => result.url().endsWith("/api") && result.request().postDataJSON().action === "patch");
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  const rejected = await reply;
  assert.equal(rejected.status(), 409);
  assert.deepEqual(rejected.request().postDataJSON().patch, { name: draft, expected_path: oldPath });
  assert.equal((await rejected.json()).reason, "path_changed");
  await dialog.getByRole("alert").getByText(/刷新/).waitFor();
  assert.equal(await name.inputValue(), draft);
  assert.deepEqual(traffic.splice(0), [patch]);

  await assert.rejects(change("--name", draft, "--expected-path", oldPath), { code: 3, stderr: /刷新/ });
  assert.deepEqual(traffic.splice(0), [patch]);
  const tagged = await change("--tags", "归档");
  assert.deepEqual([tagged.name, tagged.tags], [newer, ["归档"]]);
  assert.deepEqual(traffic.splice(0), ["GET /containers?ids=" + id, patch]);
  const renamed = await change("--name", draft, "--expected-path", file.folder + "/" + newer);
  assert.equal(renamed.name, draft);
  assert.deepEqual(traffic.splice(0), [patch]);
});

async function checkDismissedRename(t, scenario) {
  const fixture = await startFixture(t);
  const { browser, entrance, endpoint, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const occupied = "占用.txt";
  await writeFile(join(source, folder, occupied), "already published");
  fixture.cli(source, "commit", `${folder}/${occupied}`);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const notice = page.locator("#notice");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) })
    .getByRole("button", { name: "移动或重命名文件", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称", exact: true }).fill(occupied);
  const stale = scenario === "refresh";
  if (stale) fixture.cli(source, "recycle", "move", file.container_id);
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "patch",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  let listingFailures = 0;
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.equal(status, stale ? 404 : 409);
    if (!stale) {
      assert.equal(body.code, "remote_conflict");
      assert.equal(body.reason, "target_occupied");
      assert.match(body.message, /名称|改名/);
    }
    if (scenario === "dialog") await page.keyboard.press("Escape");
    else await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });

    if (scenario === "dialog") {
      await button("断开连接").click();
      await dialog.getByRole("button", { name: "取消", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
    } else if (scenario === "target") {
      fixture.cli(source, "logout");
      await button("刷新").click();
      await button("连接服务器").waitFor();
      fixture.cli(source, "login", endpoint);
      await button("刷新").click();
      await button("disk0").waitFor();
    } else if (stale) {
      await page.route("**/api", route => {
        if (route.request().postDataJSON().action !== "list") return route.fallback();
        ++listingFailures;
        return route.fulfill({ status: 502, json: { message: "follow-up listing failed" } });
      });
    }

    release();
    await finish();
    assert.ok(await dialog.isHidden());
    if (scenario && !stale) {
      assert.ok(await notice.isHidden());
    } else {
      assert.equal(await notice.getByText("移动或重命名文件失败：" + body.message, { exact: true }).count(), 1);
      assert.ok(await notice.isVisible());
      await notice.getByRole("button", { name: "关闭提示", exact: true }).click();
      await notice.waitFor({ state: "hidden" });
    }
    if (stale) assert.equal(listingFailures, 1);
    const names = fixture.list("/" + folder).map(item => item.name).sort();
    assert.deepEqual(names, stale ? [occupied] : [file.name, occupied].sort());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a tag update does not reload the recycle list", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder } = fixture;
  const [file] = fixture.list("/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href);
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await button("添加标签").click();
  await dialog.getByRole("textbox", { name: "标签，用逗号分隔" }).fill("新的标签");
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "patch");
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    assert.equal(await response, 200);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    const recycle = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "recycle_list");
    await button("回收站").click();
    assert.equal((await recycle).status(), 200);
    const count = requests("recycle_list").length;
    release();
    await finish();
    assert.equal(requests("recycle_list").length, count, "tag changes do not affect recycled items");
    assert.ok(fixture.list("/" + folder)[0].tags.includes("新的标签"));
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("closing a pending rename shows its failed receipt without reopening the dialog", { timeout: 30_000 },
  t => checkDismissedRename(t));
test("a failed dismissed rename cannot notify after a newer dialog was opened and closed", { timeout: 30_000 },
  t => checkDismissedRename(t, "dialog"));
test("a failed dismissed rename cannot notify after leaving and returning to the same server", { timeout: 30_000 },
  t => checkDismissedRename(t, "target"));
test("closing a pending rename preserves the original 404 when follow-up listing fails", { timeout: 30_000 },
  t => checkDismissedRename(t, "refresh"));

test("opening a stale renamed row refreshes the displayed file and its location", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list(`/${folder}`);
  const name = file.name;
  const renamed = "已经改名.txt";
  const moved = "/disk0/归档";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);

  async function openCurrent(label) {
    await button(label).waitFor();
    const lists = requests("list").length;
    await button(label).click();
    await fileDetails(page, label).getByText("v1", { exact: true }).waitFor();
    assert.equal(requests("list").length, lists);
  }

  async function openStale(label) {
    const lists = requests("list").length;
    const trigger = await button(label).elementHandle();
    await button(label).click();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.equal(requests("list").length, lists + 1);
    assert.ok(await page.locator("#details").isHidden());
  }

  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await openCurrent(name);
  fixture.cli(source, "patch", file.container_id, "--name", renamed);
  await writeFile(join(source, folder, name), "different replacement bytes");
  const { data: { container: replacement } } = fixture.cli(source, "commit", `${folder}/${name}`);
  assert.notEqual(replacement.container_id, file.container_id);

  await openStale(name);
  assert.equal(await row(name).getAttribute("data-row-key"), replacement.container_id);
  assert.equal(await row(renamed).getAttribute("data-row-key"), file.container_id);
  await row(name).getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  const { entries: [removed] } = fixture.cli(source, "recycle", "ls");
  assert.equal(removed.container.container_id, replacement.container_id);
  assert.equal(fixture.list(`/${folder}`)[0].container_id, file.container_id);

  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  await search.fill(renamed);
  await row(renamed).getByText(`/${folder}`, { exact: true }).waitFor();
  fixture.cli(source, "patch", file.container_id, "--folder", moved);
  await openStale(renamed);
  assert.equal(await search.inputValue(), renamed);
  assert.equal(await button(renamed).getAttribute("title"), `${moved}/${renamed}`);
  await openCurrent(renamed);
});

test("refresh clears a directory and its details after the directory is moved elsewhere", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const details = page.locator("#details");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("原件.txt").click();
  await fileDetails(page, "原件.txt").waitFor();
  fixture.cli(source, "mv-folder", "/" + folder, "/disk0/资料归档");
  await button("刷新").click();

  const dialog = page.getByRole("dialog");
  await dialog.getByRole("alert").waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  assert.ok(await button("原件.txt").isHidden());
  assert.ok(await details.isHidden());
  assert.equal(await button("根目录").getAttribute("aria-current"), "location");
  await button("disk0").click();
  await button("资料归档").click();
  const path = page.getByRole("navigation", { name: "当前路径" });
  assert.equal(await path.getByRole("button", { name: "资料归档", exact: true }).getAttribute("aria-current"), "location");
  await button("原件.txt").click();
  await fileDetails(page, "原件.txt").waitFor();
  await details.getByRole("button", { name: "恢复到工作区", exact: true }).waitFor();
});

test("refresh returns to the files root after a case-only directory rename", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  fixture.cli(source, "mv-folder", `/${folder}`, "/disk0/Reports");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("Reports").click();
  await button("原件.txt").click();
  await fileDetails(page, "原件.txt").waitFor();

  fixture.cli(source, "mv-folder", "/disk0/Reports", "/disk0/REPORTS");
  const requests = observeApi(page);
  const listing = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().filter?.folder === "/disk0/Reports");
  await button("刷新").click();
  assert.equal((await listing).status(), 404);
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("alert").getByText(/folder not found/).waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await crumb("根目录").waitFor();
  assert.equal(await crumb("根目录").getAttribute("aria-current"), "location");
  assert.ok(await button("原件.txt").isHidden());
  assert.ok(await page.locator("#details").isHidden());
  await button("disk0").waitFor();
  assert.deepEqual(requests("list").map(request => request.filter.folder), ["/disk0/Reports", "/"]);
  await button("disk0").click();
  await button("REPORTS").click();
  await button("原件.txt").waitFor();
});

test("a stale target conflict does not leave the current file directory", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, root } = await startFixture(t);
  const workspace = join(root, "第二个工作区");
  await mkdir(workspace);
  const context = await browser.newContext();
  context.setDefaultTimeout(8_000);
  const page = await context.newPage();
  const second = await context.newPage();
  const button = (tab, name) => tab.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button(page, "disk0").click();
  await button(page, "资料").click();
  await button(page, "原件.txt").waitFor();
  await second.goto(entrance.origin, { waitUntil: "domcontentloaded" });
  await button(second, "工作区").click();
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.route("**/api", async route => {
    const { action, filter } = route.request().postDataJSON();
    if (action === "list" && filter.folder === `/${folder}`) {
      entered.resolve();
      await release.promise;
    }
    await route.continue();
  });
  const requests = observeApi(page);
  try {
    await button(page, "刷新").click();
    await entered.promise;
    await button(second, "选择工作区").click();
    await second.getByRole("textbox", { name: "工作区目录" }).fill(workspace);
    await button(second, "保存").click();
    await button(second, "第二个工作区").waitFor();
    release.resolve();

    const dialog = page.getByRole("dialog");
    await dialog.getByText(/工作区或服务器已切换/).waitFor();
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
    assert.deepEqual(requests("list").map(request => request.filter.folder), [`/${folder}`]);
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a stale rename after a third-party move between folders preserves both copies", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t, { secondFolder: true });
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, "unsaved local draft");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const requests = observeApi(page);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const save = async () => {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("移动或重命名文件").click();
  await save();
  assert.deepEqual(requests("patch"), []);

  await button("移动或重命名文件").click();
  assert.equal(await dialog.getByRole("textbox", { name: "目录路径" }).inputValue(), "/" + folder);
  const destination = "/disk1/已移动";
  const moved = fixture.cli(source, "patch", file.container_id, "--folder", destination);
  assert.equal(moved.container_id, file.container_id);
  const name = "只改名.txt";
  const nameField = dialog.getByRole("textbox", { name: "名称" });
  await nameField.fill(name);
  const rejected = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "patch");
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  assert.equal((await rejected).status(), 409);
  await dialog.getByRole("alert").getByText(/路径|path/i).waitFor();
  assert.equal(await nameField.inputValue(), name);
  assert.deepEqual(requests("patch"), [{ action: "patch", id: file.container_id,
    patch: { name, expected_path: file.folder + "/" + file.name } }]);
  assert.deepEqual(fixture.list("/" + folder), []);
  const [current] = fixture.list(destination);
  assert.deepEqual([current.container_id, current.name, current.latest_version], [moved.container_id, file.name, 1]);
  assert.equal(fixture.cli(mirror, "status").entries[0].container_id, file.container_id);

  const target = join(mirror, destination, file.name);
  await assert.rejects(stat(target), { code: "ENOENT" });
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  await page.locator("#crumbs").getByRole("button", { name: "根目录", exact: true }).click();
  await button("disk1").click();
  await button("已移动").click();
  await button(file.name).click();
  const checkout = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "checkout");
  await fileDetails(page, file.name).getByRole("button", { name: "恢复到工作区", exact: true }).click();
  const receipt = await checkout;
  assert.deepEqual([receipt.status(), receipt.request().postDataJSON().id], [409, moved.container_id]);
  await page.getByRole("button", { name: "备份后恢复", exact: true }).waitFor();
  await assert.rejects(stat(target), { code: "ENOENT" });
  assert.equal(await readFile(local, "utf8"), "unsaved local draft");
});

test("a mutation refresh updates the selected file's name and tags without reloading history", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  await fixture.updateOriginal("a second published version");
  const [file] = fixture.list("/" + folder);
  const other = "另一个文件.txt";
  const renamed = "远端刚改名.txt";
  fixture.cli(source, "patch", file.container_id, "--tags", "原有");
  await writeFile(join(source, folder, other), "different file contents");
  const { data: { container } } = fixture.cli(source, "commit", `${folder}/${other}`);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const history = page.locator("#details");
  await history.getByText("v1", { exact: true }).waitFor();
  const reads = requests("detail").length;
  const { response, release } = await holdApiResponse(page, request => request.action === "recycle");
  try {
    await row(other).getByRole("button", { name: "移入回收站", exact: true }).click();
    await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
    assert.equal(await response, 200);
    fixture.cli(source, "patch", file.container_id, "--name", renamed);
    fixture.cli(source, "patch", file.container_id, "--tags", "原有,另一端新增");
    await button(file.name).focus();
    release();
    await row(renamed).getByText("另一端新增", { exact: true }).waitFor();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await button(renamed).getAttribute("aria-current"), "true");
    assert.ok(await button(renamed).evaluate(node => node === document.activeElement));
    const historyName = await history.getAttribute("aria-label");
    await button("裁剪历史").click();
    await button("下一步").click();
    await dialog.getByText(`/${folder}/${renamed}`, { exact: true }).waitFor();
    await dialog.getByRole("button", { name: "取消", exact: true }).click();
    await button("添加标签").click();
    const editorPath = await dialog.locator("#dialog-body > p").textContent();
    const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
    await tags.fill((await tags.inputValue()) + ",本次新增");
    assert.equal(requests("detail").length, reads);
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });

    const [saved] = fixture.list("/" + folder);
    assert.deepEqual(new Set(saved.tags), new Set(["原有", "另一端新增", "本次新增"]));
    assert.equal(historyName, renamed);
    assert.equal(editorPath, `/${folder}/${renamed}`);
    assert.equal(fixture.cli(source, "recycle", "ls").entries[0].container.container_id, container.container_id);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("refresh preserves the newer file selection while its details are loading", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const name = "第二个文件.txt";
  await writeFile(join(source, folder, name), "new file");
  const { data: { container } } = fixture.cli(source, "commit", folder + "/" + name);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const details = page.locator("#details");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("原件.txt").click();
  await fileDetails(page, "原件.txt").waitFor();

  let captured;
  let resume;
  const pending = new Promise(resolve => { captured = resolve; });
  const gate = new Promise(resolve => { resume = resolve; });
  const requested = [];
  await page.route("**/api", async route => {
    const { action, id } = route.request().postDataJSON();
    if (action === "detail") requested.push(id);
    if (action !== "detail" || id !== container.container_id) return route.continue();
    const response = await route.fetch();
    captured();
    await gate;
    await route.fulfill({ response });
  });
  try {
    await button(name).click();
    await pending;
    await details.waitFor({ state: "hidden" });
    await button("刷新").click();
    await page.waitForFunction(() => !document.getElementById("refresh").disabled);
    resume();
    await fileDetails(page, name).waitFor();
    assert.deepEqual(requested, [container.container_id]);
  } finally {
    resume();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late list preserves metadata loaded by a newer file selection", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "patch", file.container_id, "--tags", "旧标签");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).waitFor();
  const { response, release } = await holdApiResponse(page, request => request.action === "list",
    result => result.json());
  try {
    await button("刷新").click();
    assert.deepEqual((await response).containers[0].tags, ["旧标签"]);
    fixture.cli(source, "patch", file.container_id, "--tags", "新标签");
    const detail = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "detail");
    await button(file.name).click();
    assert.deepEqual((await (await detail).json()).container.tags, ["新标签"]);
    await fileDetails(page, file.name).waitFor();

    release();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    await button("添加标签").click();
    const tags = page.getByRole("dialog").getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
    assert.equal(await tags.inputValue(), "新标签");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkLateRefreshFailure(t, heldAction) {
  let rejectListing = false;
  const fixture = await startFixture(t, { observeServer(request, response) {
    const url = new URL(request.url, "http://localhost");
    if (rejectListing && request.method === "GET" && url.pathname === "/containers" && url.searchParams.has("folder")) {
      rejectListing = false;
      response.writeHead(502, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ message: "fixture listing unavailable" }));
    }
  } });
  const page = await fixture.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const alert = dialog.getByRole("alert");
  await page.goto(fixture.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("原件.txt").click();
  await button("恢复到工作区").waitFor();

  const refresh = button("刷新");
  const { response, release } = await holdApiResponse(page, request => request.action === heldAction);
  try {
    rejectListing = true;
    await refresh.click();
    assert.equal(await response, heldAction === "session" ? 200 : 502);
    await button("添加标签").click();
    const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
    await tags.fill("尚未保存的标签");
    release();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.equal(await tags.inputValue(), "尚未保存的标签");
    assert.ok(await alert.isHidden());
    assert.equal(rejectListing, false);
    await dialog.getByRole("button", { name: "取消", exact: true }).click();

    rejectListing = true;
    await refresh.click();
    await dialog.getByRole("heading", { name: "操作失败", exact: true }).waitFor();
    await alert.getByText(/fixture listing unavailable/).waitFor();
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a late file list error leaves a newer tag editor alone", { timeout: 30_000 },
  t => checkLateRefreshFailure(t, "list"));
test("a refresh error also leaves a tag editor opened during its session check alone", { timeout: 30_000 },
  t => checkLateRefreshFailure(t, "session"));

test("a successful tag edit cannot report a failed follow-up listing in another tag editor", { timeout: 30_000 }, async t => {
  let rejectListing = false;
  const fixture = await startFixture(t, { observeServer(request, response) {
    const url = new URL(request.url, "http://localhost");
    if (rejectListing && request.method === "GET" && url.pathname === "/containers" && url.searchParams.has("folder")) {
      rejectListing = false;
      response.writeHead(502, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ message: "fixture follow-up list unavailable" }));
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const original = "原件.txt";
  const other = "另一文件.txt";
  const saved = "已成功保存";
  const draft = "另一文件的未保存标签";
  await writeFile(join(source, folder, other), "another independent file");
  await fixture.cliAsync(source, "commit", `${folder}/${other}`);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
  const edit = async name => {
    await button(name).click();
    await fileDetails(page, name).waitFor();
    await button("添加标签").click();
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await edit(original);
  await tags.fill(saved);

  const { response, release } = await holdApiResponse(page, request => request.action === "patch");
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    assert.equal(await response, 200);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await edit(other);
    await tags.fill(draft);
    const listing = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "list");
    rejectListing = true;
    release();
    assert.equal((await listing).status(), 502);
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.equal(await tags.inputValue(), draft);
    assert.ok(await dialog.getByRole("alert").isHidden());
    const { containers } = await fixture.cliAsync(source, "ls", "/" + folder);
    assert.deepEqual(containers.find(file => file.name === original).tags, [saved]);
    assert.deepEqual(containers.find(file => file.name === other).tags, []);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a pending refresh keeps the tag draft while the selected file is renamed", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [item] = fixture.list("/" + folder);
  const original = fixture.cli(source, "patch", item.container_id, "--tags", "原有,待移除");
  const name = "另一端重命名.txt";
  const draft = "尚未保存标签";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = label => page.getByRole("button", { name: label, exact: true });
  const dialog = page.getByRole("dialog");
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(original.name).click();
  await fileDetails(page, original.name).waitFor();
  const { response, release } = await holdApiResponse(page, request => request.action === "session");
  try {
    await button("刷新").click();
    assert.equal(await response, 200);
    await button("添加标签").click();
    const wanted = ["原有", draft];
    await tags.fill(wanted.join(","));
    fixture.cli(source, "patch", original.container_id, "--name", name);
    fixture.cli(source, "patch", original.container_id, "--tags", "待移除,来自另一端");
    release();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    assert.equal(await tags.inputValue(), wanted.join(","));
    assert.equal(await page.locator("#details").getAttribute("aria-label"), name);
    assert.ok(await dialog.getByRole("alert").isHidden());
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    const [saved] = fixture.list("/" + folder);
    assert.deepEqual([saved.container_id, saved.name, saved.tags], [original.container_id, name, [draft, "来自另一端"].sort()]);
    assert.deepEqual(requests("patch"), [{ action: "patch", id: original.container_id,
      patch: { tags: wanted, expected_tags: original.tags } }]);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a failed refresh after tagging a renamed file leaves its newer tag editor intact", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const name = "另一端重命名.txt";
  const saved = "已保存标签";
  const draft = "后来输入的标签草稿";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = label => page.getByRole("button", { name: label, exact: true });
  const dialog = page.getByRole("dialog");
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(original.name).click();
  await fileDetails(page, original.name).waitFor();
  await button("添加标签").click();
  await tags.fill(saved);
  fixture.cli(source, "patch", original.container_id, "--name", name);
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "patch",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  let failures = 0;
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.container.container_id, body.container.name, body.container.tags],
      [200, original.container_id, name, [saved]]);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await button("添加标签").click();
    await tags.fill(draft);
    await page.route("**/api", route => {
      if (route.request().postDataJSON().action !== "list") return route.fallback();
      ++failures;
      return route.fulfill({ status: 502, json: { message: "fixture follow-up listing unavailable" } });
    });
    release();
    await finish();
    assert.equal(failures, 1);
    assert.equal(requests("patch").length, 1);
    const [published] = fixture.list("/" + folder);
    assert.deepEqual([published.container_id, published.name, published.tags], [original.container_id, name, [saved]]);
    assert.equal(await tags.inputValue(), draft);
    assert.ok(await dialog.getByRole("alert").isHidden());
    await dialog.getByRole("button", { name: "取消", exact: true }).click();
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
  await button("刷新").click();
  await button(name).waitFor();
  await page.locator("#rows").getByText(saved, { exact: true }).waitFor();
});

test("a delayed file rename keeps the selected file and pagination in another directory", { timeout: 30_000 }, async t => {
  const other = "disk0/其他目录";
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === "/" + other) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const renamed = "已经改名.txt";
  await mkdir(join(source, other));
  for (const name of ["a.txt", "b.txt", "c.txt"]) {
    const path = other + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) })
    .getByRole("button", { name: "移动或重命名文件", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称", exact: true }).fill(renamed);
  const finish = await watchDialogSubmit(page);
  const samples = [];
  page.on("request", request => { if (new URL(request.url()).pathname.startsWith("/transfer/")) samples.push(request.url()); });
  const { response, release } = await holdApiResponse(page, request => request.action === "patch",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.container.container_id, body.container.name], [200, file.container_id, renamed]);
    await page.getByRole("progressbar", { name: "更新文件", exact: true }).waitFor();
    assert.deepEqual(samples, []);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });

    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("其他目录").click();
    await row("a.txt").waitFor();
    const more = button("加载下一页");
    await more.click();
    await row("b.txt").click();
    const history = fileDetails(page, "b.txt");
    await history.waitFor();
    const lists = requests("list").length;

    release();
    await finish();
    await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    assert.ok(await history.isVisible());
    assert.equal(await row("b.txt").getAttribute("aria-current"), "true");
    assert.equal(requests("list").length, lists);
    assert.deepEqual(requests("patch").map(request => request.patch), [{ name: renamed, expected_path: file.folder + "/" + file.name }]);
    await more.click();
    await row("c.txt").waitFor();
    assert.ok(await history.isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a delayed file move refreshes the destination parent after creating a child", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const parent = "/disk0/Report";
  const destination = parent + "/新子目录/更深一层";
  fixture.cli(source, "mkdir", parent);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const waiting = Promise.withResolvers(), release = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "patch") {
      waiting.resolve();
      await release.promise;
    }
    await route.continue();
  });
  try {
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await row("disk0").click();
    await row("资料").click();
    await page.getByRole("row").filter({ has: button(file.name) })
      .getByRole("button", { name: "移动或重命名文件", exact: true }).click();
    await dialog.getByRole("textbox", { name: "目录路径", exact: true }).fill(destination);
    const finish = await watchDialogSubmit(page);
    const accepted = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "patch");
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await waiting.promise;
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("Report").click();
    await page.getByText("此处没有文件。", { exact: true }).waitFor();
    assert.ok(await row("新子目录").isHidden());

    release.resolve();
    const receipt = await accepted;
    assert.equal(receipt.status(), 200);
    assert.equal((await receipt.json()).container.folder, destination);
    await finish();
    await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    await row("新子目录").click();
    await row("更深一层").click();
    await row(file.name).waitFor();
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkFileRenameReceipt(t, switchWorkspace) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, endpoint, root } = fixture;
  const [file] = fixture.list("/" + folder);
  const selected = "另一个文件.txt";
  const path = folder + "/" + selected;
  await writeFile(join(source, path), "other published content");
  fixture.cli(source, "commit", path);
  const renamed = "已经改名.txt";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) })
    .getByRole("button", { name: "移动或重命名文件", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称", exact: true }).fill(renamed);
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "patch",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.container.container_id, body.container.name], [200, file.container_id, renamed]);
    assert.equal(fixture.list("/" + folder).find(item => item.container_id === file.container_id).name, renamed);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await row(selected).click();
    await fileDetails(page, selected).waitFor();

    if (switchWorkspace) {
      const other = join(root, "第二个工作区");
      await mkdir(other);
      await button("工作区").click();
      await button("选择工作区").click();
      await dialog.getByRole("textbox", { name: "工作区目录", exact: true }).fill(other);
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await button("第二个工作区").waitFor();
      await page.getByText("没有本地变更。", { exact: true }).waitFor();
      const browsed = requests("browse_workspace").length;
      release();
      await finish();
      assert.equal(requests("browse_workspace").length, browsed);
      assert.ok(await page.locator("#notice").isHidden());
    } else {
      await fixture.restart("different-fixture-password");
      const declined = page.waitForResponse(reply => reply.url().endsWith("/api") && reply.status() === 401 &&
        reply.request().postDataJSON().action === "list");
      release();
      assert.equal((await declined).request().postDataJSON().filter.folder, "/" + folder);
      await finish();
      await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
      assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), endpoint);
      await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    }
    assert.deepEqual(requests("patch").map(request => request.patch), [{ name: renamed, expected_path: file.folder + "/" + file.name }]);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}
test("a saved file rename keeps its result when the current directory reconnects", { timeout: 30_000 },
  t => checkFileRenameReceipt(t, false));
test("a late accepted file rename does not notify a deliberately selected workspace", { timeout: 30_000 },
  t => checkFileRenameReceipt(t, true));

test("a delayed tag save preserves the current page and selection in an unrelated folder", { timeout: 30_000 }, async t => {
  const next = "disk0/其他目录";
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === "/" + next) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const saved = "已保存的标签";
  await mkdir(join(source, next));
  for (const name of ["a.txt", "b.txt", "c.txt"]) {
    const path = next + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(file.name).click();
  await fileDetails(page, file.name).waitFor();
  await button("添加标签").click();
  await dialog.getByRole("textbox", { name: "标签，用逗号分隔" }).fill(saved);
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "patch",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.container.container_id, body.container.tags], [200, file.container_id, [saved]]);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("其他目录").click();
    await row("a.txt").waitFor();
    await button("刷新").click();
    await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
    const more = button("加载下一页");
    await more.click();
    await row("b.txt").click();
    const history = fileDetails(page, "b.txt");
    await history.waitFor();
    const lists = requests("list").length;

    release();
    await finish();
    assert.equal(requests("patch").length, 1);
    assert.ok(await row("b.txt").isVisible());
    assert.ok(await history.isVisible());
    assert.equal(await row("b.txt").getAttribute("aria-current"), "true");
    assert.equal(requests("list").length, lists);
    await more.click();
    await row("c.txt").waitFor();
    assert.ok(await history.isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkLateMutationKeepsAnotherFolder(t, operation, alreadyRecycled = false) {
  const sibling = "资料归档";
  const other = "disk0/" + sibling;
  const fixture = await startFixture(t, { secondFolder: operation === "move_folder", observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === "/" + other) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const { containers: [original] } = await fixture.cliAsync(source, "ls", "/" + folder);
  await mkdir(join(source, other));
  for (const name of ["a.txt", "b.txt", "c.txt"]) {
    const path = other + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  const file = operation === "recycle";
  const moving = operation === "move_folder";
  if (file) {
    await row("资料").click();
    await row(original.name).click();
    await fileDetails(page, original.name).waitFor();
  }
  const actionLabel = file ? "移入回收站" : moving ? "移动或重命名文件夹" : "删除文件夹";
  await page.getByRole("row").filter({ has: page.getByRole("button", { name: file ? original.name : "资料", exact: true }) })
    .getByRole("button", { name: actionLabel, exact: true }).click();
  if (moving) await dialog.getByRole("textbox", { name: "目录路径" }).fill("/disk1");
  else if (!file) await dialog.getByRole("checkbox").check();
  if (alreadyRecycled) await fixture.cliAsync(source, "recycle", "move", original.container_id);
  const finished = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === operation);
  try {
    await dialog.getByRole("button", { name: file ? actionLabel : moving ? "保存" : "删除", exact: true }).click();
    assert.equal(await response, alreadyRecycled ? 404 : 200);
    if (moving) await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    if (file) await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row(sibling).click();
    await row("a.txt").waitFor();
    const more = page.getByRole("button", { name: "加载下一页", exact: true });
    await more.click();
    await row("b.txt").click();
    const history = fileDetails(page, "b.txt");
    await history.waitFor();
    const lists = requests("list").length;

    release();
    await finished();
    assert.equal(requests("list").length, lists);
    assert.equal(await row("b.txt").getAttribute("aria-current"), "true");
    assert.ok(await history.isVisible());
    const notice = page.locator(alreadyRecycled ? "#notice[data-error]" : "#notice:not([data-error])");
    const success = file ? "已移入回收站。" : moving ? "已保存。" : /已回收 1 个文件/;
    await notice.getByText(alreadyRecycled ? /移入回收站失败.*container not found/ : success).waitFor();
    if (alreadyRecycled) assert.ok((await notice.textContent()).includes(`/${folder}/${original.name}`));
    await more.click();
    await row("c.txt").waitFor();
    assert.ok(await history.isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}
test("a late recycle receipt leaves another folder's second page and history alone", { timeout: 30_000 },
  t => checkLateMutationKeepsAnotherFolder(t, "recycle"));
test("a late missing recycle result leaves another folder's second page and history alone", { timeout: 30_000 },
  t => checkLateMutationKeepsAnotherFolder(t, "recycle", true));
test("a move between folders preserves pagination and history in an unrelated folder", { timeout: 30_000 },
  t => checkLateMutationKeepsAnotherFolder(t, "move_folder"));
test("a recursive recycle preserves pagination and history in an unrelated folder", { timeout: 30_000 },
  t => checkLateMutationKeepsAnotherFolder(t, "delete_folder"));

test("a late recycle conflict leaves a newly requested file history usable", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const name = "另一个文件.txt";
  await writeFile(join(source, folder, name), "second file");
  const { data: { container: other } } = fixture.cli(source, "commit", folder + "/" + name);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href);
  await button("disk0").click();
  await button("资料").click();
  await button(original.name).click();
  await fileDetails(page, original.name).waitFor();
  await page.getByRole("row").filter({ has: button(original.name) }).getByRole("button", { name: "移入回收站" }).click();
  await fixture.updateOriginal("another version before confirmation");
  const recycle = await holdApiResponse(page, request => request.action === "recycle");
  let history;
  try {
    const finished = await watchDialogSubmit(page);
    await dialog.getByRole("button", { name: "移入回收站" }).click();
    assert.equal(await recycle.response, 409);
    await dialog.waitFor({ state: "hidden" });
    history = await holdApiResponse(page, request => request.action === "detail" && request.id === other.container_id);
    await button(name).click();
    assert.equal(await history.response, 200);
    recycle.release();
    await finished();
    assert.ok(await dialog.isHidden());
    await page.locator("#notice[data-error]").getByText(/请刷新版本信息后重新确认/).waitFor();
    history.release();
    await fileDetails(page, name).waitFor();
    assert.equal(await button(name).getAttribute("aria-current"), "true");
  } finally {
    recycle.release();
    history?.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkLateRecycleRefreshesGlobalFilter(t, byTag) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const term = byTag ? "全局筛选" : original.name;
  if (byTag) fixture.cli(source, "patch", original.container_id, "--tags", term);
  await mkdir(join(source, "disk0/其他目录"));
  await writeFile(join(source, "disk0/其他目录/另一个文件.txt"), "these bytes stay");
  await fixture.cliAsync(source, "commit", "disk0/其他目录/另一个文件.txt");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(original.name).click();
  await fileDetails(page, original.name).waitFor();
  await page.getByRole("row").filter({ has: page.getByRole("button", { name: original.name, exact: true }) })
    .getByRole("button", { name: "移入回收站", exact: true }).click();
  const entered = Promise.withResolvers();
  const publish = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "recycle") {
      entered.resolve();
      await publish.promise;
    }
    await route.continue();
  });
  try {
    const finished = await watchDialogSubmit(page);
    await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
    await entered.promise;
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("其他目录").click();
    await row("另一个文件.txt").waitFor();
    const filter = page.locator(byTag ? "#filters [name=tag]" : "#search");
    await filter.fill(term);
    await filter.press("Enter");
    await row(original.name).waitFor();
    assert.equal(await row(original.name).getAttribute("title"), "/" + folder + "/" + original.name);

    publish.resolve();
    await finished();
    await row(original.name).waitFor({ state: "hidden" });
    await page.locator("#notice").getByText("已移入回收站。", { exact: true }).waitFor();
    assert.equal(await filter.inputValue(), term);
  } finally {
    publish.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
}
test("a late recycle still refreshes a global file search in another folder", { timeout: 30_000 },
  t => checkLateRecycleRefreshesGlobalFilter(t, false));
test("a late recycle still refreshes a global tag filter in another folder", { timeout: 30_000 },
  t => checkLateRecycleRefreshesGlobalFilter(t, true));

test("a delayed tag save updates the folder the edited file actually moved to", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const destination = "/disk0/移到这里";
  const saved = "随文件保存的标签";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(file.name).click();
  await fileDetails(page, file.name).waitFor();
  await button("添加标签").click();
  await dialog.getByRole("textbox", { name: "标签，用逗号分隔" }).fill(saved);
  const finish = await watchDialogSubmit(page);

  const pending = Promise.withResolvers();
  const release = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "patch") {
      pending.resolve();
      await release.promise;
    }
    await route.continue();
  });
  try {
    const result = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "patch");
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await pending.promise;
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    fixture.cli(source, "patch", file.container_id, "--folder", destination);
    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("移到这里").click();
    await row(file.name).waitFor();
    const tag = page.locator("#rows").getByText(saved, { exact: true });
    assert.ok(await tag.isHidden());

    release.resolve();
    const reply = await result;
    assert.equal(reply.status(), 200);
    assert.equal((await reply.json()).container.folder, destination);
    await finish();
    await tag.waitFor();
    assert.equal(fixture.list(destination)[0].container_id, file.container_id);
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("saving tags preserves the history view without another history request", { timeout: 30_000 }, async t => {
  let rejectDetail;
  const fixture = await startFixture(t, { observeServer(request, response) {
    if (request.method === "GET" && request.url === rejectDetail) {
      rejectDetail = undefined;
      response.writeHead(502, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ message: "fixture history unavailable" }));
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
  const tag = "已经保存";
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await fileDetails(page, file.name).waitFor();
  await button("添加标签").click();
  await tags.fill(tag);

  const requests = observeApi(page);
  const finish = await watchDialogSubmit(page);
  const response = action => page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === action);
  const saved = response("patch");
  rejectDetail = `/containers/${file.container_id}`;
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  assert.equal((await saved).status(), 200);
  await finish();

  const { containers } = await fixture.cliAsync(source, "ls", "/" + folder);
  assert.deepEqual(containers[0].tags, [tag]);
  assert.equal(await page.locator("#form-dialog").evaluate(element => element.open), false);
  assert.deepEqual(requests("detail"), []);
  assert.ok(await fileDetails(page, file.name).isVisible());
  await page.getByText(tag, { exact: true }).waitFor();
  const read = response("detail");
  await button("刷新").click();
  assert.equal((await read).status(), 502);
  await dialog.getByRole("alert").getByText(/fixture history unavailable/).waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await button("添加标签").click();
  assert.equal(await tags.inputValue(), tag);
});

test("a successful checkout cannot report a failed browse in a newer workspace form", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  const index = join(mirror, ".zxs", "workspace.sqlite");
  const savedIndex = index + ".original";
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await rm(local);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  const checkout = page.getByRole("row").filter({ has: button(file.name) })
    .getByRole("button", { name: "重新检出", exact: true });
  const { response, release } = await holdCheckoutResponse(page);
  let indexMoved = false;
  try {
    await checkout.click();
    assert.equal(await response, 200);
    assert.equal(await readFile(local, "utf8"), "published content");
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录", exact: true });
    await path.fill("尚未保存的工作区路径");
    await rename(index, savedIndex);
    indexMoved = true;
    await mkdir(index);
    const browse = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "browse_workspace");
    release();
    const failed = await browse;
    assert.equal(failed.status(), 400);
    assert.match((await failed.json()).message, /workspace index must be a regular file/);
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.equal(await path.inputValue(), "尚未保存的工作区路径");
    assert.ok(await dialog.getByRole("alert").isHidden());
    assert.equal(await readFile(local, "utf8"), "published content");
  } finally {
    if (indexMoved) {
      await rm(index, { recursive: true, force: true });
      await rename(savedIndex, index);
    }
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("saving an unchanged folder leaves the local mirror untouched but a case-only rename still runs", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, mirror } = fixture;
  const name = "Reports";
  const path = `disk0/${name}`;
  fixture.cli(source, "mv-folder", `/${folder}`, `/${path}`);
  const [file] = fixture.list(`/${path}`);
  fixture.cli(mirror, "checkout", file.container_id);
  const original = join(mirror, path, file.name);
  const renamed = "远端改名.txt";
  fixture.cli(source, "patch", file.container_id, "--name", renamed);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = label => page.getByRole("button", { name: label, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  const edit = () => page.getByRole("row").filter({ has: button(name) })
    .getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  const save = () => dialog.getByRole("button", { name: "保存", exact: true }).click();
  const nameField = dialog.getByRole("textbox", { name: "名称" });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await edit();
  assert.equal(await nameField.inputValue(), name);
  assert.equal(await dialog.getByRole("textbox", { name: "目录路径" }).inputValue(), "/disk0");
  await save();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(requests("move_folder"), []);
  assert.equal(await readFile(original, "utf8"), "published content");
  await assert.rejects(stat(join(mirror, path, renamed)), { code: "ENOENT" });

  await edit();
  const upper = "REPORTS";
  await nameField.fill(upper);
  const changed = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "move_folder");
  await save();
  const response = await changed;
  assert.equal(response.status(), 200);
  assert.equal((await response.json()).folder, `/disk0/${upper}`);
  assert.deepEqual(requests("move_folder"), [{ action: "move_folder", from: `/${path}`, name: upper, folder: "/disk0" }]);
  const [moved] = fixture.list(`/disk0/${upper}`);
  assert.deepEqual([moved.container_id, moved.folder, moved.name], [file.container_id, `/disk0/${upper}`, renamed]);
});

async function checkFolderMoveRejection(t, sourceMoved) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const oldName = "资料";
  const target = "占用目标";
  const moved = "另一端移动";
  fixture.cli(source, "mkdir", "/disk0/" + target);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const field = dialog.getByRole("textbox", { name: "名称", exact: true });
  const draft = sourceMoved ? "我要保存的名称" : target;
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await row(oldName).getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  await field.fill(draft);
  if (sourceMoved) fixture.cli(source, "mv-folder", "/" + folder, "/disk0/" + moved);
  const lists = requests("list").length;
  const rejected = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "move_folder");
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  assert.equal((await rejected).status(), sourceMoved ? 404 : 409);
  await dialog.getByRole("alert").getByText(sourceMoved ? /folder not found/ : /already exists/).waitFor();
  assert.equal(await field.inputValue(), draft);
  assert.equal(await dialog.getByRole("textbox", { name: "目录路径", exact: true }).inputValue(), "/disk0");
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.ok(await button(target).isVisible());
  if (sourceMoved) {
    assert.ok(await button(oldName).isHidden());
    await button(moved).click();
  } else await button(oldName).click();
  await button("原件.txt").waitFor();
  assert.deepEqual(requests("list").slice(lists, -1).map(item => item.filter.folder), sourceMoved ? ["/disk0"] : []);
  assert.equal(requests("move_folder").length, 1);
}

test("a folder move with a missing source refreshes Files while retaining the draft", { timeout: 30_000 },
  t => checkFolderMoveRejection(t, true));
test("a folder move with an occupied destination retains the draft without refreshing", { timeout: 30_000 },
  t => checkFolderMoveRejection(t, false));

test("new empty-folder submission keeps its receipt when the viewed folder moves", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, data } = fixture;
  const name = "新增空目录";
  const relative = folder + "/" + name;
  await rm(join(mirror, folder, ".zxsignore"));
  await mkdir(join(mirror, relative));
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  const submit = page.getByRole("row").filter({ has: button(name) })
    .getByRole("button", { name: "提交目录", exact: true });
  const { response, release } = await holdApiResponse(page, request => request.action === "commit_directory",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await submit.click();
    const { status, body } = await response;
    assert.deepEqual([status, body.created_folders, body.issues], [200, 1, []]);
    assert.ok((await stat(join(data, relative))).isDirectory());
    await button("文件").click();
    await button("disk0").click();
    await button("资料").click();
    await button("原件.txt").waitFor();
    fixture.cli(source, "mv-folder", "/" + folder, "/disk0/已移动");
    const missing = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().filter?.folder === "/" + folder && reply.status() === 404);
    release();
    await missing;
    await page.locator("#notice").getByText("已创建 1 个空文件夹。", { exact: true }).waitFor();
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "根目录");
    assert.ok(await dialog.isHidden());
    assert.ok((await stat(join(data, "disk0/已移动", name))).isDirectory());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

for (const [snapshotBeforeSubmit, title] of [
  [false, "a submitted folder can open its files even when the optional refresh fails"],
  [true, "directory submission refreshes after the earlier browse snapshot finishes"],
]) test(title, { timeout: 35_000 }, async t => {
  const fixture = await startFixture(t, { recordOpens: !snapshotBeforeSubmit });
  const { browser, entrance, folder, mirror, source, data, root } = fixture;
  const child = "新增文件夹";
  const filename = "计划表 草稿.txt";
  const relative = folder + "/" + child;
  const local = join(mirror, relative, filename);
  const contents = "new file contents";
  await rm(join(mirror, folder, ".zxsignore"));
  await mkdir(join(mirror, relative));
  await writeFile(local, contents);
  if (snapshotBeforeSubmit) fixture.cli(source, "mkdir", "/" + relative);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const selected = page.locator("#crumbs [aria-current=location]");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  await row(child).click();
  if (!snapshotBeforeSubmit) {
    const opened = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "open");
    await row(filename).click();
    assert.equal((await opened).status(), 200);
    for (let attempt = 0; attempt < 100; attempt++) {
      if (await readFile(join(root, "opened"), "utf8").catch(() => null) === local) break;
      await delay(20);
    }
    assert.equal(await readFile(join(root, "opened"), "utf8"), local);
  }

  const submitted = Promise.withResolvers();
  const deliverSubmit = Promise.withResolvers();
  const startSubmit = Promise.withResolvers();
  const previous = Promise.withResolvers();
  const deliverPrevious = Promise.withResolvers();
  const initial = Promise.withResolvers();
  const deliverInitial = Promise.withResolvers();
  const followUp = Promise.withResolvers();
  let holdPrevious = false;
  let childReads = 0;
  await page.route("**/api", async route => {
    const request = route.request().postDataJSON();
    if (request.action === "commit_directory") {
      if (snapshotBeforeSubmit) await startSubmit.promise;
      const response = await route.fetch();
      submitted.resolve([response.status(), await response.json()]);
      await deliverSubmit.promise;
      return route.fulfill({ response });
    }
    if (request.action !== "list") return route.continue();
    if (request.filter.folder === "/" + folder && holdPrevious) {
      holdPrevious = false;
      const response = await route.fetch();
      previous.resolve(response.status());
      await deliverPrevious.promise;
      return route.fulfill({ response });
    }
    if (request.filter.folder !== "/" + relative) return route.continue();
    if (++childReads === 1) {
      const response = await route.fetch();
      initial.resolve([response.status(), await response.json()]);
      await deliverInitial.promise;
      return route.fulfill({ response });
    }
    if (!snapshotBeforeSubmit) {
      await route.fulfill({ status: 502, json: { message: "fixture transient read error" } });
      followUp.resolve(502);
    } else {
      const response = await route.fetch();
      await route.fulfill({ response });
      followUp.resolve(response.status());
    }
  });
  try {
    await button("提交当前目录").click();
    if (!snapshotBeforeSubmit) await submitted.promise;
    await button("文件").click();
    await row("disk0").click();
    await row("资料").click();
    await row(child).waitFor();
    holdPrevious = true;
    await button("刷新").click();
    assert.equal(await previous.promise, 200);

    await row(child).click();
    const [browseStatus, snapshot] = await initial.promise;
    assert.equal(browseStatus, 200);
    assert.equal(snapshot.containers.some(container => container.name === filename), !snapshotBeforeSubmit);
    startSubmit.resolve();
    const [status, report] = await submitted.promise;
    assert.deepEqual([status, report.committed, report.issues], [200, 1, []]);
    assert.equal(await readFile(join(data, relative, filename, "v000001", filename), "utf8"), contents);

    deliverSubmit.resolve();
    await page.locator("#notice").getByText("已提交 1 项。", { exact: true }).waitFor();
    deliverPrevious.resolve();
    deliverInitial.resolve();
    assert.equal(await followUp.promise, snapshotBeforeSubmit ? 200 : 502);
    await page.locator("#table:not([aria-busy])").waitFor();
    assert.equal(await selected.textContent(), child);
    assert.ok(await row("原件.txt").isHidden());
    await row(filename).click();
    await fileDetails(page, filename).getByRole("heading", { name: "历史版本", exact: true }).waitFor();
    assert.ok(await page.getByRole("dialog").isHidden());
    assert.equal(requests("commit_directory").length, 1);
  } finally {
    startSubmit.resolve();
    deliverSubmit.resolve();
    deliverPrevious.resolve();
    deliverInitial.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a delayed folder move does not reset the recycle pages opened meanwhile", { timeout: 30_000 }, async t => {
  let paginate = false;
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://127.0.0.1");
    if (paginate && request.method === "GET" && url.pathname === "/recycle") {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const file = (await fixture.cliAsync(source, "ls", "/" + folder)).containers[0];
  const renamed = "/disk0/已移动";
  for (const name of ["回收甲.txt", "回收乙.txt", "回收丙.txt"]) {
    const path = folder + "/" + name;
    await writeFile(join(source, path), name);
    const { data: { container } } = await fixture.cliAsync(source, "commit", path);
    await fixture.cliAsync(source, "recycle", "move", container.container_id);
  }
  const { entries } = await fixture.cliAsync(source, "recycle", "ls");
  const names = entries.map(entry => entry.container.name);
  paginate = true;

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await page.getByRole("row").filter({ has: button("资料") })
    .getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称", exact: true }).fill("已移动");
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "move_folder",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.folder, body.issues], [200, renamed, []]);
    const { containers } = await fixture.cliAsync(source, "ls", renamed);
    assert.equal(containers[0].container_id, file.container_id);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });

    await button("回收站").click();
    await row(names[0]).waitFor();
    const more = button("加载下一页");
    await more.click();
    await row(names[1]).waitFor();
    const listings = requests("recycle_list").length;
    release();
    await finish();
    await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    assert.ok(await row(names[1]).isVisible());
    assert.equal(requests("recycle_list").length, listings);
    assert.equal(requests("move_folder").length, 1);
    await more.click();
    await row(names[2]).waitFor();
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

for (const [scenario, title] of [
  ["outage", "a folder rename keeps the keyboard parent browse when its optional refresh fails"],
  ["earlier", "a folder rename updates the earlier snapshot after keyboard navigation"],
  ["retired", "a further keyboard navigation retires the queued folder rename refresh"],
]) test(title, { timeout: 30_000 }, async t => {
  const earlier = scenario === "earlier";
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source, data } = fixture;
  const oldName = folder.split("/").at(-1);
  const sibling = "独立目录";
  const newName = "已重命名";
  const destination = "/disk0/" + newName;
  const name = "原件.txt";
  fixture.cli(source, "mkdir", "/disk0/" + sibling);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const active = page.locator("#crumbs [aria-current=location]");
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  const writing = Promise.withResolvers();
  const publish = Promise.withResolvers();
  const accepted = Promise.withResolvers();
  const release = Promise.withResolvers();
  const ordinary = Promise.withResolvers();
  const releaseList = Promise.withResolvers();
  const followUp = Promise.withResolvers();
  let returnReads = 0, moveCalls = 0;
  let returning = false;
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await page.getByRole("row").filter({ has: button(oldName) })
    .getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  const nameField = dialog.getByRole("textbox", { name: "名称", exact: true });
  await nameField.fill(newName);
  await page.route("**/api", async route => {
    const request = route.request().postDataJSON();
    if (request.action === "move_folder") {
      moveCalls++;
      writing.resolve();
      if (earlier) await publish.promise;
      const response = await route.fetch();
      accepted.resolve([response.status(), await response.json()]);
      await release.promise;
      return route.fulfill({ response });
    }
    if (returning && request.action === "list" && request.filter.folder === "/disk0") {
      if (++returnReads === 1) {
        const response = await route.fetch();
        ordinary.resolve([response.status(), await response.json()]);
        await releaseList.promise;
        return route.fulfill({ response });
      }
      if (earlier) {
        const response = await route.fetch();
        await route.fulfill({ response });
        followUp.resolve(response.status());
      } else {
        await route.fulfill({ status: 502, json: { message: "fixture transient list outage" } });
        followUp.resolve(502);
      }
      return;
    }
    return route.continue();
  });
  try {
    await nameField.press("Enter");
    await writing.promise;
    if (!earlier) await accepted.promise;
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    await row(sibling).click();
    await page.getByText("此处没有文件。", { exact: true }).waitFor();
    assert.equal(await active.textContent(), sibling);
    returning = true;
    await page.keyboard.press("Backspace");
    assert.equal(await active.textContent(), "disk0");
    const [listStatus, listing] = await ordinary.promise;
    assert.equal(listStatus, 200);
    assert.deepEqual(listing.folders.map(({ folder }) => folder).sort(),
      ["/disk0/" + sibling, earlier ? "/" + folder : destination].sort());
    publish.resolve();
    const [status, result] = await accepted.promise;
    assert.deepEqual([status, result.folder, result.issues], [200, destination, []]);
    assert.equal(await readFile(join(data, destination.slice(1), name, "v000001", name), "utf8"), "published content");

    release.resolve();
    await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    if (scenario === "retired") {
      assert.equal(returnReads, 1);
      await page.keyboard.press("Backspace");
      await row("disk0").waitFor();
      const readCount = requests("list").length;
      const finished = page.waitForResponse(reply => reply.url().endsWith("/api") &&
        reply.request().postDataJSON().action === "list" && reply.request().postDataJSON().filter.folder === "/disk0");
      releaseList.resolve();
      await (await finished).finished();
      await page.evaluate(async () => {
        await new Promise(requestAnimationFrame);
        await new Promise(requestAnimationFrame);
      });
      assert.equal(requests("list").length, readCount);
      assert.equal(await active.textContent(), "根目录");
      assert.ok(await row(newName).isHidden());
      assert.equal(moveCalls, 1);
      return;
    }
    releaseList.resolve();
    assert.equal(await followUp.promise, earlier ? 200 : 502);
    await page.locator("#table:not([aria-busy])").waitFor();
    await row(newName).waitFor();
    assert.ok(await row(oldName).isHidden());
    const labels = await page.locator("#rows .file-link").evaluateAll(nodes => nodes.map(n => n.getAttribute("aria-label")));
    for (let index = 0; index <= labels.indexOf(newName); index++) await page.keyboard.press("ArrowDown");
    assert.ok(await row(newName).evaluate(node => node === document.activeElement));
    await page.keyboard.press("Enter");
    await row(name).waitFor();
    assert.ok(await dialog.isHidden());
    assert.equal(await active.textContent(), newName);
    assert.equal(moveCalls, 1);
  } finally {
    publish.resolve();
    release.resolve();
    releaseList.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a saved folder move keeps its receipt when the filtered refresh reconnects", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, source, data } = fixture;
  const renamed = "/disk0/已移动";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await page.getByRole("row").filter({ has: button("资料") })
    .getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称", exact: true }).fill("已移动");
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "move_folder",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    const { status, body } = await response;
    assert.deepEqual([status, body.folder, body.issues], [200, renamed, []]);
    assert.equal(await readFile(join(data, renamed, "原件.txt", "v000001", "原件.txt"), "utf8"), "published content");
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    const search = page.getByRole("searchbox", { name: "搜索文件名" });
    await search.fill("原件");
    await row("原件.txt").getByText(renamed, { exact: true }).waitFor();

    await fixture.restart("different-fixture-password");
    const declined = page.waitForResponse(reply => reply.url().endsWith("/api") && reply.status() === 401 &&
      reply.request().postDataJSON().action === "list");
    release();
    const missing = (await declined).request().postDataJSON().filter;
    assert.equal(missing.q, "原件");
    await finish();
    await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    await page.locator("#notice").getByText("已保存。", { exact: true }).waitFor();
    assert.equal(requests("move_folder").length, 1);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkLateFolderMove(t, changeWorkspace) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(mirror, "checkout", file.container_id);
  const local = join(mirror, folder, file.name);
  await writeFile(local, "unsubmitted local edits");
  const other = join(root, "第二个工作区");
  await mkdir(join(other, "disk0"), { recursive: true });
  await writeFile(join(other, "disk0", "保留.txt"), "independent data");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.getByRole("row").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await row("资料").getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称" }).fill("已移动");
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "move_folder");
  try {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    assert.equal(await response, 200);
    assert.equal(fixture.list("/disk0/已移动")[0].container_id, file.container_id);
    assert.equal(await readFile(local, "utf8"), "unsubmitted local edits");

    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    await button("工作区").click();
    await row("disk0").waitFor();
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    if (changeWorkspace) {
      await path.fill(other);
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await button("第二个工作区").waitFor();
      await row("disk0").waitFor();
      await button("选择工作区").click();
    }
    const draft = join(root, "未保存的选择");
    await path.fill(draft);
    const listings = requests("browse_workspace").length;
    release();
    await finish();
    assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
    assert.equal(await path.inputValue(), draft);
    assert.equal(requests("browse_workspace").length, listings + (changeWorkspace ? 0 : 1));
    const notice = page.locator("#notice");
    if (changeWorkspace) assert.ok(await notice.isHidden());
    else await notice.getByText("服务器已保存，本地镜像有待处理项。", { exact: true }).waitFor();
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a late folder move preserves the new workspace's open dialog", { timeout: 30_000 },
  t => checkLateFolderMove(t, true));
test("a late folder move preserves a newer dialog in the same workspace", { timeout: 30_000 },
  t => checkLateFolderMove(t, false));

test("disconnect clears the local connection even when the server is offline", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, root } = fixture;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await fixture.stopServer();
  await button("断开连接").click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await button("连接服务器").waitFor();
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  await assert.rejects(stat(join(root, "profile", "profile.json")), { code: "ENOENT" });
});

test("a late logout cannot replace a newer connection", { timeout: 30_000 }, async t => {
  const { browser, entrance, endpoint } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();

  const { response, release } = await holdApiResponse(page, request => request.action === "logout");
  try {
    await button("断开连接").click();
    const finish = await watchDialogSubmit(page);
    await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
    assert.equal(await response, 200);
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await button("刷新").click();
    await button("连接服务器").click();
    await dialog.getByRole("textbox", { name: "服务器地址" }).fill(endpoint);
    await dialog.locator('input[name="password"]').fill("browser-fixture-password");
    await dialog.getByRole("button", { name: "登录", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await button("disk0").waitFor();

    release();
    await finish();
    assert.equal(await page.locator("#server").textContent(), endpoint);
    assert.ok(await button("disk0").isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a delayed older login cannot overwrite the newer server selection", { timeout: 30_000 }, async t => {
  const first = await startFixture(t);
  const second = await startFixture(t);
  const name = "第二台服务器.txt";
  const file = `${second.folder}/${name}`;
  await writeFile(join(second.source, file), "served only by the new connection");
  second.cli(second.source, "commit", file);
  const page = await first.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const login = dialog.getByRole("button", { name: "登录", exact: true });
  const openLogin = async endpoint => {
    await button("连接服务器").click();
    await dialog.getByRole("textbox", { name: "服务器地址" }).fill(endpoint);
    await dialog.locator('input[name="password"]').fill("browser-fixture-password");
  };
  await page.goto(first.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await button("断开连接").click();
  await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
  await button("连接服务器").waitFor();

  const isFirstLogin = ({ action, server }) => action === "login" && server === first.endpoint;
  const pending = Promise.withResolvers();
  const gate = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (isFirstLogin(route.request().postDataJSON())) {
      pending.resolve();
      await gate.promise;
    }
    await route.continue();
  });
  try {
    await openLogin(first.endpoint);
    const finish = await watchDialogSubmit(page);
    await login.click();
    await pending.promise;
    await button("关闭").click();
    await openLogin(second.endpoint);
    await login.click();
    await dialog.waitFor({ state: "hidden" });
    await button("disk0").waitFor();
    assert.equal(await page.locator("#server").textContent(), second.endpoint);

    const delayed = page.waitForResponse(result => result.url().endsWith("/api") &&
      isFirstLogin(result.request().postDataJSON()));
    gate.resolve();
    assert.equal((await delayed).status(), 409);
    await finish();
    assert.equal(await page.locator("#server").textContent(), second.endpoint);
    await button("disk0").click();
    await button("资料").click();
    await button(name).waitFor();
    assert.ok(await dialog.isHidden());
  } finally {
    gate.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late server login reply cannot replace a newer desktop connection", { timeout: 30_000 }, async t => {
  const received = Promise.withResolvers();
  const release = Promise.withResolvers();
  t.after(release.resolve);
  let hold = false;
  const first = await startFixture(t, { async observeServerReply(request, reply) {
    if (!hold || request.method !== "POST" || request.url !== "/sessions") return;
    hold = false;
    received.resolve(reply.statusCode);
    await release.promise;
  } });
  const second = await startFixture(t);
  const name = "第二台服务器的文件.txt";
  const path = second.folder + "/" + name;
  await writeFile(join(second.source, path), "served only by the second fixture");
  await second.cliAsync(second.source, "commit", path);
  const page = await first.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const profile = join(first.root, "profile", "profile.json");
  const server = page.locator("#server");
  const action = (reply, name) => reply.url().endsWith("/api") && reply.request().postDataJSON().action === name;

  await page.goto(first.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  assert.equal(await server.textContent(), first.endpoint);
  const late = page.waitForResponse(reply =>
    action(reply, "login") && reply.request().postDataJSON().server === first.endpoint, { timeout: 15_000 });
  void late.catch(() => {});
  try {
    hold = true;
    // The form is only available when disconnected. Use its ordinary login action
    // here to reauthenticate while the first connection is still selected.
    await page.evaluate(async server => {
      const { api } = await import("/api.js");
      void api("login", { server, password: "browser-fixture-password" }).catch(() => {});
    }, first.endpoint);
    // The real server issued a session; its complete reply has not reached the desktop.
    assert.equal(await received.promise, 201);
    await button("断开连接").click();
    await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
    await button("连接服务器").waitFor();
    assert.equal(await server.textContent(), "尚未连接");
    await assert.rejects(stat(profile), { code: "ENOENT" });

    await button("连接服务器").click();
    await dialog.getByRole("textbox", { name: "服务器地址" }).fill(second.endpoint);
    await dialog.getByLabel("口令").fill("browser-fixture-password");
    await dialog.getByRole("button", { name: "登录", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await server.textContent(), second.endpoint);
    await button("disk0").click();
    await button("资料").click();
    await button(name).waitFor();

    release.resolve();
    assert.equal((await late).status(), 409);
    assert.equal(JSON.parse(await readFile(profile, "utf8")).endpoint, second.endpoint);
    const refreshed = page.waitForResponse(reply => action(reply, "list"));
    await button("刷新").click();
    const listing = await refreshed;
    assert.equal(listing.status(), 200);
    assert.ok((await listing.json()).containers.some(item => item.name === name));
    await button(name).waitFor();
    assert.equal(await server.textContent(), second.endpoint);
    assert.ok(await dialog.isHidden());
  } finally {
    release.resolve();
  }
});

test("an outstanding list cannot restore remote rows after disconnect", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(fixture.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("原件.txt").waitFor();

  let captured;
  let resume;
  const pending = new Promise(resolve => { captured = resolve; });
  const gate = new Promise(resolve => { resume = resolve; });
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action !== "list") return route.continue();
    const response = await route.fetch();
    captured(response.status());
    await gate;
    await route.fulfill({ response });
  });
  try {
    await button("刷新").click();
    assert.equal(await pending, 200);
    await button("断开连接").click();
    await page.getByRole("dialog").getByRole("button", { name: "断开连接", exact: true }).click();
    await button("连接服务器").waitFor();
    resume();
    await page.waitForFunction(() => !document.querySelector("#refresh").disabled);
    assert.equal(await page.locator("#server").textContent(), "尚未连接");
    assert.ok(await button("原件.txt").isHidden());
    assert.equal(await page.locator("#table").getAttribute("aria-busy"), null);
  } finally {
    resume();
    await page.unroute("**/api");
  }
});

async function checkListControlsAfterSwitch(t, append) {
  const options = append ? { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === "/disk0/资料") {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } } : undefined;
  const first = await startFixture(t, options);
  const second = await startFixture(t, options);
  const oldFile = "a-old.txt";
  const newFile = "b-new.txt";
  const extra = "c-on-new-list.txt";
  async function publish(fixture, name) {
    const path = fixture.folder + "/" + name;
    await writeFile(join(fixture.source, path), name);
    await fixture.cliAsync(fixture.source, "commit", path);
  }
  await publish(first, oldFile);
  await publish(second, newFile);
  if (append) await publish(second, extra);
  const page = await first.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const control = button(append ? "加载下一页" : "刷新");
  const matches = ({ action, filter }) => action === "list" &&
    filter.folder === "/" + first.folder && Boolean(filter.cursor) === append;
  await page.goto(first.entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(oldFile).waitFor();

  let captured = false;
  const retired = await holdApiResponse(page, request => {
    if (captured || !matches(request)) return false;
    captured = true;
    return true;
  });
  let current;
  try {
    await control.click();
    assert.equal(await retired.response, 200);
    await page.locator("#account").click();
    await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
    await button("连接服务器").waitFor();
    assert.equal(await page.locator("#server").textContent(), "尚未连接");

    await page.locator("#account").click();
    await dialog.getByRole("textbox", { name: "服务器地址" }).fill(second.endpoint);
    await dialog.getByLabel("口令").fill("browser-fixture-password");
    await dialog.getByRole("button", { name: "登录", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await row("disk0").click();
    await row("资料").click();
    await row(newFile).waitFor();
    assert.equal(await page.locator("#server").textContent(), second.endpoint);
    assert.ok(await control.isEnabled());
    assert.equal(await row(extra).count(), 0);
    if (!append) await publish(second, extra);

    current = await holdApiResponse(page, matches);
    await control.click();
    assert.equal(await current.response, 200);
    assert.ok(await control.isDisabled());
    const oldReply = page.waitForResponse(reply => reply.url().endsWith("/api") && matches(reply.request().postDataJSON()));
    retired.release();
    await (await oldReply).json();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.ok(await control.isDisabled());
    assert.equal(await control.getAttribute("aria-busy"), "true");
    assert.equal(await row(oldFile).count(), 0);

    current.release();
    await row(extra).waitFor();
    await page.waitForFunction(id => !document.getElementById(id).disabled, append ? "next" : "refresh");
    assert.ok(await dialog.isHidden());
  } finally {
    retired.release();
    current?.release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("refresh on a newly connected server does not inherit the retired refresh", { timeout: 30_000 },
  t => checkListControlsAfterSwitch(t, false));
test("pagination on a newly connected server does not inherit the retired request", { timeout: 30_000 },
  t => checkListControlsAfterSwitch(t, true));

async function navigationBrowseFixture(t) {
  const before = "/disk0/资料", after = "/disk0/下一目录";
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" &&
        [before, after].includes(url.searchParams.get("folder"))) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, source } = fixture;
  const old = ["a-old.txt", "b-old.txt"], current = ["a-new.txt", "b-new.txt"];
  await mkdir(join(source, after.slice(1)));
  for (const [directory, names] of [[before, old], [after, current]]) {
    for (const name of names) {
      const path = directory.slice(1) + "/" + name;
      await writeFile(join(source, path), name);
      await fixture.cliAsync(source, "commit", path);
    }
  }

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const folderList = (directory, append) => ({ action, filter }) =>
    action === "list" && filter.folder === directory && Boolean(filter.cursor) === append;
  const waitForApi = matches => page.waitForResponse(reply =>
    reply.url().endsWith("/api") && matches(reply.request().postDataJSON()));
  const navigate = async () => {
    await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
    await row("下一目录").click();
    await row(current[0]).waitFor();
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(old[0]).waitFor();
  return { fixture, page, button, row, before, after, old, current, folderList, waitForApi, navigate };
}

for (const append of [false, true]) {
  const label = append ? "load the next page" : "refresh";
  test("a new folder can " + label + " before the previous folder finishes", { timeout: 30_000 }, async t => {
    const { page, button, row, before, after, old, current, folderList, waitForApi, navigate } = await navigationBrowseFixture(t);
    const control = button(append ? "加载下一页" : "刷新");
    const previous = folderList(before, append);
    const retired = await holdApiResponse(page, previous);
    let replacement;
    try {
      await control.click();
      assert.equal(await retired.response, 200);
      await navigate();
      assert.ok(await control.isEnabled());
      await row(current[0]).click();
      await fileDetails(page, current[0]).waitFor();

      replacement = await holdApiResponse(page, folderList(after, append));
      await control.click();
      assert.equal(await replacement.response, 200);
      const oldReply = waitForApi(previous);
      retired.release();
      await (await oldReply).json();
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.equal(await control.getAttribute("aria-busy"), "true");
      assert.equal(await row(old[Number(append)]).count(), 0);
      assert.ok(await fileDetails(page, current[0]).isVisible());
      assert.ok(await page.getByRole("dialog").isHidden());

      replacement.release();
      if (append) await row(current[1]).waitFor();
      await page.waitForFunction(id => !document.getElementById(id).disabled, append ? "next" : "refresh");
      assert.equal(await row(current[0]).getAttribute("aria-current"), "true");
    } finally {
      retired.release();
      replacement?.release();
      await page.unrouteAll({ behavior: "wait" });
    }
  });
}

test("refreshing an unchanged session keeps keyboard focus on the current folder breadcrumb", { timeout: 30_000 }, async t => {
  const { browser, entrance } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").waitFor();
  const session = await holdApiResponse(page, ({ action }) => action === "session");
  try {
    await button("刷新").click();
    assert.equal(await session.response, 200);
    const path = page.locator("#crumbs [aria-current=location]");
    await path.focus();
    session.release();
    await page.waitForFunction(() => !document.getElementById("refresh").disabled);
    assert.ok(await path.evaluate(node => node === document.activeElement));
  } finally {
    session.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late refresh session check keeps the new folder's later page and selection", { timeout: 30_000 }, async t => {
  const { fixture, page, button, row, after, current, folderList, waitForApi, navigate } = await navigationBrowseFixture(t);
  const requests = observeApi(page);
  const session = ({ action }) => action === "session";
  const retired = await holdApiResponse(page, session, result => result.json());
  try {
    await button("刷新").click();
    assert.equal((await retired.response).server, fixture.endpoint);
    await navigate();
    await button("加载下一页").click();
    await row(current[1]).click();
    await fileDetails(page, current[1]).waitFor();
    const path = page.locator("#crumbs [aria-current=location]");
    await path.focus();
    assert.ok(await path.evaluate(node => node === document.activeElement));

    const oldReply = waitForApi(session);
    retired.release();
    await (await oldReply).json();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.waitForFunction(() => !document.getElementById("refresh").disabled);
    assert.equal(requests("list").filter(folderList(after, false)).length, 1);
    assert.equal(await row(current[1]).getAttribute("aria-current"), "true");
    assert.ok(await path.evaluate(node => node === document.activeElement));
    assert.ok(await fileDetails(page, current[1]).isVisible());
  } finally {
    retired.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function filteredBrowseFixture(t) {
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.has("q")) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, source } = fixture;
  const common = "a-team-report.txt";
  const oldPage = "b-team-only.txt";
  const newPage = "b-report-only.txt";
  for (const name of [common, oldPage, newPage]) {
    const path = folder + "/" + name;
    await writeFile(join(source, path), name);
    await fixture.cliAsync(source, "commit", path);
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const query = page.getByRole("searchbox", { name: "搜索文件名" });
  const searchList = (q, append) => ({ action, filter }) =>
    action === "list" && filter.q === q && Boolean(filter.cursor) === append;
  const waitForApi = matches => page.waitForResponse(reply =>
    reply.url().endsWith("/api") && matches(reply.request().postDataJSON()));
  const search = async q => {
    const result = waitForApi(searchList(q, false));
    await query.fill(q);
    assert.equal((await result).status(), 200);
    await row(common).waitFor();
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await search("team");
  return { fixture, page, button, row, common, oldPage, newPage, query, search, searchList, waitForApi };
}

async function checkRetiredFilteredBrowse(t, append, status = 200) {
  const { fixture, page, button, row, common, oldPage, newPage, query, search, searchList, waitForApi } =
    await filteredBrowseFixture(t);
  const control = button(append ? "加载下一页" : "刷新");
  await row(common).click();
  await fileDetails(page, common).waitFor();
  const matches = searchList("team", append);
  const retired = await holdApiResponse(page, matches);
  let current;
  try {
    if (status === 502) await fixture.stopServer();
    await control.click();
    assert.equal(await retired.response, status);
    assert.ok(await control.isDisabled());
    if (status === 502) await fixture.restart();

    await search("report");
    assert.ok(await control.isEnabled());
    assert.equal(await row(common).getAttribute("aria-current"), "true");
    assert.ok(await fileDetails(page, common).isVisible());
    current = await holdApiResponse(page, searchList("report", append));
    await control.click();
    assert.equal(await current.response, 200);
    const oldReply = waitForApi(matches);
    retired.release();
    await (await oldReply).json();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.equal(await control.getAttribute("aria-busy"), "true");
    assert.equal(await row(oldPage).count(), 0);
    assert.ok(await page.getByRole("dialog").isHidden());

    current.release();
    if (append) await row(newPage).waitFor();
    await page.waitForFunction(id => !document.getElementById(id).disabled, append ? "next" : "refresh");
    assert.ok(await fileDetails(page, common).isVisible());
    assert.equal(await query.inputValue(), "report");
    assert.equal(await page.locator("#server").textContent(), fixture.endpoint);
  } finally {
    retired.release();
    current?.release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("changing search releases the retired refresh without unlocking its replacement", { timeout: 30_000 },
  t => checkRetiredFilteredBrowse(t, false));
test("changing search releases the retired next page without unlocking its replacement", { timeout: 30_000 },
  t => checkRetiredFilteredBrowse(t, true));
test("changing search after a server restart does not inherit the failed next page", { timeout: 30_000 },
  t => checkRetiredFilteredBrowse(t, true, 502));

test("a late refresh session check keeps the newer search page and selection", { timeout: 30_000 }, async t => {
  const { fixture, page, button, row, newPage, query, search, searchList, waitForApi } = await filteredBrowseFixture(t);
  const requests = observeApi(page);
  const session = ({ action }) => action === "session";
  const retired = await holdApiResponse(page, session, result => result.json());
  try {
    await button("刷新").click();
    assert.equal((await retired.response).server, fixture.endpoint);
    await search("report");
    await button("加载下一页").click();
    await row(newPage).click();
    await fileDetails(page, newPage).waitFor();
    const reads = () => requests("list").filter(searchList("report", false)).length;
    const count = reads();

    const oldReply = waitForApi(session);
    retired.release();
    await (await oldReply).json();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.waitForFunction(() => !document.getElementById("refresh").disabled);
    assert.equal(reads(), count);
    assert.equal(await query.inputValue(), "report");
    assert.equal(await row(newPage).getAttribute("aria-current"), "true");
    assert.ok(await fileDetails(page, newPage).isVisible());
    assert.ok(await page.getByRole("dialog").isHidden());
  } finally {
    retired.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("cancelling login after a password reset leaves the account disconnected", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(fixture.entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await fixture.restart("different-fixture-password");
  await button("刷新").click();
  await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
  assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), fixture.endpoint);
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  await button("连接服务器").click();
  await dialog.getByRole("textbox", { name: "服务器地址" }).fill(fixture.endpoint);
  await dialog.getByLabel("口令").fill("different-fixture-password");
  await dialog.getByRole("button", { name: "登录", exact: true }).click();
  await button("disk0").waitFor();
});

test("a rejected workspace sync reconnects without blocking local search", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  const sessions = requests("session").length;
  await button("同步已追踪").click();
  await page.getByText("没有需要同步的项目。", { exact: true }).waitFor();
  assert.equal(requests("session").length, sessions);

  const password = "different-fixture-password";
  await fixture.restart(password);
  await button("同步已追踪").click();
  await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
  assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), fixture.endpoint);
  assert.equal(requests("session").length, sessions + 1);
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(file.name);
  await row(file.name).waitFor();
  assert.equal(await readFile(join(mirror, folder, file.name), "utf8"), "published content");

  await button("连接服务器").click();
  await dialog.getByRole("textbox", { name: "服务器地址" }).fill(fixture.endpoint);
  const passwordField = dialog.getByLabel("口令");
  await passwordField.fill("wrong-fixture-password");
  await button("登录").click();
  await dialog.getByRole("alert").waitFor();
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  await passwordField.fill(password);
  await button("登录").click();
  await dialog.waitFor({ state: "hidden" });
  await button("同步已追踪").waitFor();
});

test("authentication recovery opens the root of a workspace selected in another tab", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, endpoint, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  const otherName = "第二工作区";
  const other = join(root, otherName);
  const draft = "新工作区草稿.txt";
  const password = "changed-workspace-recovery-password";
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await mkdir(other);
  await writeFile(join(other, draft), "new workspace original");

  const context = await browser.newContext();
  context.setDefaultTimeout(8_000);
  const page = await context.newPage();
  const peer = await context.newPage();
  const button = (tab, name) => tab.getByRole("button", { name, exact: true });
  const row = (tab, name) => tab.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = tab => tab.getByRole("dialog");
  const current = tab => tab.locator("#crumbs [aria-current=location]");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button(page, "工作区").click();
  await row(page, "disk0").click();
  await row(page, "资料").click();
  await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
  assert.equal(await current(page).textContent(), "资料");
  await fixture.restart(password);
  const { response, release } = await holdApiResponse(page, request => request.action === "sync");
  try {
    await button(page, "同步已追踪").click();
    assert.equal(await response, 401);

    await peer.goto(entrance.origin, { waitUntil: "domcontentloaded" });
    await dialog(peer).getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    await dialog(peer).getByRole("button", { name: "取消", exact: true }).click();
    await button(peer, "工作区").click();
    await button(peer, "选择工作区").click();
    await dialog(peer).getByRole("textbox", { name: "工作区目录" }).fill(other);
    await dialog(peer).getByRole("button", { name: "保存", exact: true }).click();
    await row(peer, draft).waitFor();

    release();
    const login = dialog(page);
    await login.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    assert.equal(await current(page).textContent(), otherName);
    assert.equal(requests("browse_workspace").at(-1).directory, ".");
    assert.equal(await login.getByRole("textbox", { name: "服务器地址" }).inputValue(), endpoint);
    await login.getByLabel("口令").fill(password);
    await login.getByRole("button", { name: "登录", exact: true }).click();
    await login.waitFor({ state: "hidden" });
    await row(page, draft).waitFor();
    assert.equal(await current(page).textContent(), otherName);
    assert.equal(requests("sync").length, 1);
    assert.equal(await readFile(join(other, draft), "utf8"), "new workspace original");
    assert.equal(await readFile(join(mirror, folder, file.name), "utf8"), "published content");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkRejectedFileAction(t, editing) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const restore = button("恢复到工作区");
  await restore.waitFor();
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔" });
  const draft = "尚未保存的标签";
  if (editing) {
    await button("添加标签").click();
    await tags.fill(draft);
  }

  await fixture.restart("different-fixture-password");
  const sessions = requests("session").length;
  const action = editing ? "patch" : "checkout";
  const rejected = page.waitForResponse(response =>
    response.url().endsWith("/api") && response.request().postDataJSON().action === action);
  await (editing ? button("保存") : restore).click();
  assert.equal((await rejected).status(), 401);
  if (editing) {
    await dialog.getByRole("alert").waitFor();
    assert.equal(await dialog.getByRole("heading").textContent(), "编辑标签");
    assert.equal(await tags.inputValue(), draft);
    assert.equal(requests("session").length, sessions);
    await dialog.getByRole("button", { name: "取消", exact: true }).click();
  }
  await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
  assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), fixture.endpoint);
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  assert.equal(requests("session").length, sessions + 1);
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  await button("工作区").click();
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(file.name);
  await page.locator("#rows").getByRole("button", { name: file.name, exact: true }).waitFor();
  assert.equal(requests(action).length, 1);
}

test("a rejected history restore asks to reconnect without retrying the restore", { timeout: 30_000 },
  t => checkRejectedFileAction(t, false));
test("a rejected tag edit keeps the draft until the form closes and then asks to reconnect", { timeout: 30_000 },
  t => checkRejectedFileAction(t, true));

test("history checkout keeps its receipt and defers reconnect until a newer tag editor closes", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, endpoint } = fixture;
  await fixture.updateOriginal("published second version");
  const [file] = fixture.list("/" + folder);
  const other = "第二个文件.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, folder, other), "other published bytes");
  fixture.cli(source, "commit", folder + "/" + other);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const restore = fileDetails(page, file.name).locator(".version")
    .filter({ has: page.getByText("v1", { exact: true }) }).getByRole("button", { name: "恢复到工作区", exact: true });
  await restore.waitFor();
  // This case observes the receipt through a server restart, independently of its auto-dismiss timer.
  await page.clock.install();
  await page.clock.pauseAt(await page.evaluate(() => Date.now() + 100));

  const pending = Promise.withResolvers();
  const gate = Promise.withResolvers();
  await page.route("**/api", async route => {
    const { action, id } = route.request().postDataJSON();
    if (action === "detail" && id === file.container_id) {
      pending.resolve();
      await gate.promise;
    }
    await route.continue();
  });
  const receipt = page.locator("#notice").getByText(/已恢复 v1 到工作区.*待提交/);
  try {
    await restore.click();
    await pending.promise;
    await receipt.waitFor();
    assert.equal(await readFile(join(mirror, folder, file.name), "utf8"), "published content");

    await button(other).click();
    await fileDetails(page, other).waitFor();
    await button("添加标签").click();
    const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
    await tags.fill("未保存的标签");
    await fixture.restart("changed-after-checkout");
    const rejected = page.waitForResponse(reply => reply.url().endsWith("/api") && reply.status() === 401 &&
      reply.request().postDataJSON().action === "detail");
    const sessions = requests("session").length;
    gate.resolve();
    await rejected;
    assert.equal(await tags.inputValue(), "未保存的标签");
    assert.equal(requests("session").length, sessions);
    assert.ok(await receipt.isVisible());

    await dialog.getByRole("button", { name: "取消", exact: true }).click();
    await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
    assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), endpoint);
    assert.equal(await page.locator("#server").textContent(), "尚未连接");
    assert.equal(requests("session").length, sessions + 1);
    assert.equal(requests("checkout").length, 1);
    assert.ok(await receipt.isVisible());
  } finally {
    gate.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a partial directory submission keeps its report when the server password changes", { timeout: 30_000 }, async t => {
  const password = "different-fixture-password";
  let uploads = 0;
  let fixture;
  fixture = await startFixture(t, { async observeServer(request) {
    if (fixture && request.method === "POST" && request.url === "/containers" && ++uploads === 2) {
      await fixture.restart(password);
    }
  } });
  const { browser, entrance, folder, mirror, data } = fixture;
  const names = ["A-first.txt", "B-rejected.txt", "C-not-attempted.txt"];
  await rm(join(mirror, folder, ".zxsignore"));
  for (const name of names) await writeFile(join(mirror, folder, name), name);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  await row(names[0]).waitFor();
  const sessions = requests("session").length;
  const browses = requests("browse_workspace").length;
  const batch = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "commit_directory");
  const submit = button("提交当前目录");
  await submit.click();
  const completed = await batch;
  assert.equal(completed.status(), 200);
  const result = await completed.json();
  assert.equal(result.committed, 1);
  assert.equal(result.remaining, 1);
  assert.deepEqual(result.issues.map(issue => issue.path), [`${folder}/${names[1]}`]);
  assert.match(result.issues[0].reason, /HTTP 401/);
  await dialog.getByRole("heading", { name: "目录提交结果", exact: true }).waitFor();
  await dialog.getByText("已提交 1 项，1 项待处理，1 项尚未尝试。", { exact: true }).waitFor();
  await dialog.getByText(`${folder}/${names[1]}`, { exact: true }).waitFor();
  assert.equal(requests("browse_workspace").length, browses);
  assert.equal(requests("session").length, sessions);
  assert.equal(uploads, 2);
  assert.equal(await readFile(join(data, folder, names[0], "v000001", names[0]), "utf8"), names[0]);
  for (const name of names.slice(1)) await assert.rejects(stat(join(data, folder, name)), { code: "ENOENT" });
  for (const name of names) assert.equal(await readFile(join(mirror, folder, name), "utf8"), name);

  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
  const server = dialog.getByRole("textbox", { name: "服务器地址" });
  assert.equal(await server.inputValue(), fixture.endpoint);
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  assert.equal(requests("session").length, sessions + 1);
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(names[0]);
  await row(names[0]).waitFor();
  assert.equal(requests("commit_directory").length, 1);

  await button("连接服务器").click();
  await server.fill(fixture.endpoint);
  await dialog.getByLabel("口令").fill(password);
  await button("登录").click();
  await dialog.waitFor({ state: "hidden" });
  await submit.click();
  await page.getByText("已提交 2 项。", { exact: true }).waitFor();
  assert.equal(requests("commit_directory").length, 2);
  assert.equal(uploads, 4);
  const { containers } = await fixture.cliAsync(mirror, "ls", "/" + folder);
  const files = containers.filter(file => names.includes(file.name));
  assert.deepEqual(new Map(files.map(file => [file.name, file.latest_version])), new Map(names.map(name => [name, 1])));
});

async function closePartialReport(page, endpoint) {
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await dialog.getByRole("heading", { name: "连接服务器", exact: true }).waitFor();
  assert.equal(await dialog.getByRole("textbox", { name: "服务器地址" }).inputValue(), endpoint);
  assert.equal(await page.locator("#server").textContent(), "尚未连接");
  await dialog.getByRole("button", { name: "取消", exact: true }).click();
}

async function reconnectForSync(page, endpoint, password) {
  const dialog = page.getByRole("dialog");
  await page.getByRole("button", { name: "连接服务器", exact: true }).click();
  await dialog.getByRole("textbox", { name: "服务器地址" }).fill(endpoint);
  await dialog.getByLabel("口令").fill(password);
  await dialog.getByRole("button", { name: "登录", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
}

test("a partial workspace sync reports completed files and leaves local search available", { timeout: 30_000 }, async t => {
  const password = "different-fixture-password";
  let fixture;
  let syncing = false;
  let downloads = 0;
  fixture = await startFixture(t, { async observeServer(request) {
    if (syncing && request.method === "GET" && request.url.endsWith("/payload") && ++downloads === 2) {
      await fixture.restart(password);
    }
  } });
  const { browser, entrance, folder, mirror, source, endpoint } = fixture;
  const names = ["A-first.txt", "B-second.txt"];
  await rm(join(mirror, folder, ".zxsignore"));
  for (const name of names) {
    const path = `${folder}/${name}`;
    await writeFile(join(source, path), "v1 " + name);
    const { data: { container } } = await fixture.cliAsync(source, "commit", path);
    await fixture.cliAsync(mirror, "checkout", container.container_id);
    await writeFile(join(source, path), "v2 " + name);
    await fixture.cliAsync(source, "commit", path);
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  await page.getByText("没有本地变更。", { exact: true }).waitFor();
  const browses = requests("browse_workspace").length;
  const sessions = requests("session").length;
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "sync");
  syncing = true;
  await button("同步已追踪").click();
  const partial = await response;
  assert.equal(partial.status(), 200);
  const report = await partial.json();
  assert.equal(report.updated, 1);
  assert.equal(report.password_rejected, true);
  assert.deepEqual(report.issues.map(issue => issue.path), [`${folder}/${names[1]}`]);
  const alert = page.getByRole("dialog").getByRole("alert");
  await alert.getByText(/已同步 1 项到本地工作区/).waitFor();
  await alert.getByText(/B-second\.txt.*HTTP 401/s).waitFor();
  assert.equal(requests("browse_workspace").length, browses);
  assert.equal(requests("session").length, sessions);
  assert.equal(downloads, 2);
  assert.equal(await readFile(join(mirror, folder, names[0]), "utf8"), "v2 " + names[0]);
  assert.equal(await readFile(join(mirror, folder, names[1]), "utf8"), "v1 " + names[1]);

  await closePartialReport(page, endpoint);
  assert.equal(requests("session").length, sessions + 1);
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill("second");
  await row(names[1]).waitFor();
  assert.equal(requests("sync").length, 1);
  await reconnectForSync(page, endpoint, password);
  await button("同步已追踪").click();
  await page.getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
  assert.equal(requests("sync").length, 2);
  assert.equal(downloads, 3);
  for (const name of names) assert.equal(await readFile(join(mirror, folder, name), "utf8"), "v2 " + name);
});

test("a published folder move preserves its mirror report through password rejection", { timeout: 30_000 }, async t => {
  const password = "different-fixture-password";
  const destination = "disk0/已移动";
  let fixture;
  let moving = false;
  let moves = 0;
  fixture = await startFixture(t, { async observeServer(request) {
    if (request.method === "PATCH" && request.url === "/folders") ++moves;
    if (!moving || request.method !== "GET") return;
    const url = new URL(request.url, "http://127.0.0.1");
    if (url.pathname === "/containers" && url.searchParams.get("folder") === "/" + destination &&
        url.searchParams.get("recursive") === "true") {
      moving = false;
      await fixture.restart(password);
    }
  } });
  const { browser, entrance, folder, mirror, data, endpoint } = fixture;
  await rm(join(mirror, folder, ".zxsignore"));
  const { containers: [file] } = await fixture.cliAsync(mirror, "ls", "/" + folder);
  await fixture.cliAsync(mirror, "checkout", file.container_id);
  const original = join(mirror, folder, file.name);
  const renamed = join(mirror, destination, file.name);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await page.getByRole("row").filter({ has: button("资料") }).getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
  await dialog.getByRole("textbox", { name: "名称" }).fill("已移动");
  const listings = requests("list").length;
  const sessions = requests("session").length;
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "move_folder");
  moving = true;
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  const moved = await response;
  assert.equal(moved.status(), 200);
  const report = await moved.json();
  assert.equal(report.folder, "/" + destination);
  assert.equal(report.password_rejected, true);
  await dialog.getByRole("heading", { name: "服务器已保存，本地镜像有待处理项", exact: true }).waitFor();
  await dialog.getByText(/已移动.*HTTP 401/).waitFor();
  assert.equal(requests("list").length, listings);
  assert.equal(requests("session").length, sessions);
  assert.equal(moves, 1);
  await assert.rejects(stat(join(data, folder, file.name)), { code: "ENOENT" });
  assert.equal(await readFile(join(data, destination, file.name, "v000001", file.name), "utf8"), "published content");
  assert.equal(await readFile(original, "utf8"), "published content");
  await assert.rejects(stat(renamed), { code: "ENOENT" });

  await closePartialReport(page, endpoint);
  assert.equal(requests("session").length, sessions + 1);
  await button("工作区").click();
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(file.name);
  await page.locator("#rows").getByText(folder, { exact: true }).waitFor();
  await reconnectForSync(page, endpoint, password);
  assert.equal(requests("sync").length, 0);
  assert.equal(await readFile(original, "utf8"), "published content");
  await button("同步已追踪").click();
  await page.getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
  assert.equal(requests("move_folder").length, 1);
  assert.equal(moves, 1);
  await assert.rejects(stat(original), { code: "ENOENT" });
  assert.equal(await readFile(renamed, "utf8"), "published content");
});

test("saving unchanged tags preserves tags added elsewhere", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(source, "patch", file.container_id, "--tags", "原有");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const requests = observeApi(page);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await page.locator("#edit-tags").click();
  const dialog = page.getByRole("dialog");
  assert.equal(await dialog.locator("input[name=tags]").inputValue(), "原有");

  fixture.cli(source, "patch", file.container_id, "--tags", "原有,另一端新增");
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(requests("patch"), []);
  assert.deepEqual(new Set(fixture.list("/" + folder)[0].tags), new Set(["原有", "另一端新增"]));
});

test("Escape during IME composition keeps the tag filter text", { timeout: 30_000 }, async t => {
  const { browser, entrance } = await startFixture(t);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  const filter = page.getByRole("textbox", { name: "按标签筛选" });
  await filter.fill("文档");
  await filter.press("End");
  const session = await page.context().newCDPSession(page);
  await session.send("Input.imeSetComposition", { text: "zhong", selectionStart: 5, selectionEnd: 5 });
  assert.equal(await filter.inputValue(), "文档zhong");
  await page.keyboard.press("Escape");
  assert.equal(await filter.inputValue(), "文档zhong");
  await session.send("Input.imeSetComposition", { text: "", selectionStart: 0, selectionEnd: 0 });
  assert.equal(await filter.inputValue(), "文档");
  await page.keyboard.press("Escape");
  assert.equal(await filter.inputValue(), "");
});

test("IME confirmation and cancellation keys keep the rename dialog draft", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder } = fixture;
  const [file] = fixture.list("/" + folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button("移动或重命名文件").click();
  const dialog = page.getByRole("dialog");
  const name = dialog.getByRole("textbox", { name: "名称", exact: true });
  await name.fill("改名草稿");
  await name.press("End");
  const requests = observeApi(page);
  const session = await page.context().newCDPSession(page);
  await session.send("Input.imeSetComposition", { text: "zhong", selectionStart: 5, selectionEnd: 5 });
  assert.equal(await name.inputValue(), "改名草稿zhong");
  for (const key of ["Enter", "Escape"]) {
    await page.keyboard.press(key);
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.deepEqual(requests("patch"), []);
    assert.ok(await dialog.isVisible());
    assert.equal(await name.inputValue(), "改名草稿zhong");
  }
  await session.send("Input.imeSetComposition", { text: "", selectionStart: 0, selectionEnd: 0 });
  assert.equal(await name.inputValue(), "改名草稿");
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(requests("patch"), []);
  assert.equal(fixture.list("/" + folder)[0].name, file.name);

  await button("移动或重命名文件").click();
  await name.fill("正常保存.txt");
  await name.press("Enter");
  await dialog.waitFor({ state: "hidden" });
  await button("正常保存.txt").waitFor();
  assert.deepEqual(requests("patch"), [{ action: "patch", id: file.container_id,
    patch: { name: "正常保存.txt", expected_path: file.folder + "/" + file.name } }]);
  assert.equal(fixture.list("/" + folder)[0].name, "正常保存.txt");
});

test("desktop tag filtering keeps saved tags with and without spaces distinct", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const tag = "发版";
  const spacedTag = tag + " ";
  fixture.cli(source, "patch", original.container_id, "--tags", spacedTag);
  const other = "另一份.txt";
  const path = folder + "/" + other;
  await writeFile(join(source, path), "independent content");
  fixture.cli(source, "commit", path, "--tag", tag);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const rows = page.locator("#rows tr");
  const filter = page.getByRole("textbox", { name: "按标签筛选" });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const focused = control => control.evaluate(node => node === document.activeElement);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").waitFor();
  await page.keyboard.press("/");
  assert.ok(await focused(search));
  await page.keyboard.press("Tab");
  assert.ok(await focused(filter));
  await page.keyboard.press("Tab");
  assert.ok(await focused(button("刷新")));
  await button("工作区").click();
  await page.keyboard.press("/");
  assert.ok(await focused(search));
  await page.keyboard.press("Tab");
  assert.ok(await focused(button("刷新")));
  await button("文件").click();
  await button("disk0").waitFor();
  for (const [label, included, excluded] of [[spacedTag, original.name, other], [tag, other, original.name]]) {
    const listing = page.waitForResponse(result => {
      if (!result.url().endsWith("/api")) return false;
      const request = result.request().postDataJSON();
      return request.action === "list" && request.filter.tag !== null;
    });
    await filter.fill(label);
    assert.equal((await listing).request().postDataJSON().filter.tag, label);
    await button(included).waitFor();
    assert.equal(await rows.count(), 1);
    assert.equal(await button(excluded).count(), 0);
  }
  await filter.fill("");
  await button("disk0").waitFor();
  const form = page.locator("#filters");
  await form.evaluate(node => node.addEventListener("submit", () => { node.dataset.submitted = "true"; }, { once: true }));
  await search.fill(" 原件 ");
  await search.press("Enter");
  assert.equal(await form.getAttribute("data-submitted"), "true");
  await page.locator("#empty").getByText("此处没有文件。", { exact: true }).waitFor();
  await search.fill("原件");
  await search.press("Enter");
  await button(original.name).waitFor();
  assert.equal(await button(other).count(), 0);
});

test("workspace filename search finds clean and new local files across directories while offline", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const name = "Plan.txt";
  const path = `${folder}/${name}`;
  const otherFolder = "disk0/别处";
  const other = `${otherFolder}/${name}`;
  const draft = "本地草稿.md";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, path), "published plan");
  const published = fixture.cli(source, "commit", path).data.container;
  fixture.cli(mirror, "checkout", published.container_id);
  await mkdir(join(mirror, otherFolder));
  await writeFile(join(mirror, other), "untracked plan");
  await writeFile(join(mirror, folder, draft), "unrelated draft");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const match = parent => page.getByRole("row").filter({ has: page.getByText(parent, { exact: true }) })
    .getByRole("button", { name, exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  await row(draft).waitFor();
  const draftSubmit = page.getByRole("row").filter({ has: page.getByRole("button", { name: draft, exact: true }) })
    .getByRole("button", { name: "提交", exact: true });
  await draftSubmit.waitFor();
  assert.equal(await row(name).count(), 0);
  assert.equal(await page.getByRole("textbox", { name: "按标签筛选" }).count(), 0);
  const remoteLists = requests("list").length;

  await page.keyboard.press("/");
  assert.ok(await search.evaluate(input => input === document.activeElement));
  await search.fill("  pLaN  ");
  for (const label of ["提交当前目录", "创建 .zxsignore"]) await button(label).waitFor({ state: "hidden" });
  for (const label of ["选择工作区", "同步已追踪"]) await button(label).waitFor();
  await page.getByText("没有匹配的文件。", { exact: true }).waitFor();
  assert.deepEqual(requests("search_workspace"), [{ action: "search_workspace", query: "  pLaN  " }]);
  await search.fill("Plan");
  await match(folder).waitFor();
  await match(otherFolder).waitFor();
  assert.equal(await row(name).count(), 2);
  assert.deepEqual(requests("search_workspace").at(-1), { action: "search_workspace", query: "Plan" });

  await page.keyboard.press("Escape");
  await row(draft).waitFor();
  assert.equal(await search.inputValue(), "");
  assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  await button("提交当前目录").waitFor();

  await fixture.stopServer();
  await button("断开连接").click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "断开连接", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await button("连接服务器").waitFor();
  await row(draft).waitFor();
  await draftSubmit.waitFor({ state: "hidden" });
  await search.fill("plan");
  await page.getByText("没有匹配的文件。", { exact: true }).waitFor();
  await search.fill("Plan");
  await match(folder).waitFor();
  const local = match(otherFolder);
  const trigger = await local.elementHandle();
  await local.click();
  await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
  assert.deepEqual(requests("open"), [{ action: "open", path: other }]);
  if (await dialog.isVisible()) await page.keyboard.press("Escape");
  await search.fill("no result");
  await page.getByText("没有匹配的文件。", { exact: true }).waitFor();
  await search.fill("");
  await row(draft).waitFor();
  assert.equal(requests("browse_workspace").at(-1).directory, folder);
  assert.equal(requests("list").length, remoteLists);
});

test("a late failure opening a search result stays in the previous workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, root } = await startFixture(t);
  const workspace = "同目录第二工作区";
  const other = join(root, workspace);
  const name = "SharedPlan.txt";
  const path = folder + "/" + name;
  const previousDraft = join(root, "previous-draft.txt");
  const currentDraft = join(root, "current-draft.txt");
  await mkdir(join(other, folder), { recursive: true });
  await writeFile(join(mirror, path), "previous workspace");
  await writeFile(join(other, path), "current workspace");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = page.locator("#rows").getByRole("button", { name, exact: true });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await search.fill(name);
  await row.waitFor();
  await rename(join(mirror, path), previousDraft);
  const { response, release } = await holdApiResponse(page,
    request => request.action === "open" && request.path === path,
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    const originalButton = await row.elementHandle();
    await row.click();
    const error = await response;
    assert.equal(error.status, 400);
    assert.match(error.body.message, /local path does not exist/);

    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill(other);
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await page.locator("#crumbs").getByRole("button", { name: workspace, exact: true }).waitFor();
    await dialog.waitFor({ state: "hidden" });
    await search.fill(name);
    await row.waitFor();

    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), originalButton);
    assert.ok(await dialog.isHidden(), "the old workspace's error appeared after switching");
    assert.ok(await row.isVisible());

    await rename(join(other, path), currentDraft);
    await row.click();
    await dialog.getByText(error.body.message, { exact: true }).waitFor();
    assert.equal(await readFile(previousDraft, "utf8"), "previous workspace");
    assert.equal(await readFile(currentDraft, "utf8"), "current workspace");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("workspace search lists an allowed name without substituting a decomposed spelling", { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror } = await startFixture(t);
  const directory = join(mirror, "disk0");
  const name = "が.txt";
  const alternate = "か\u3099.txt";
  await writeFile(join(directory, alternate), "separate local file");
  if (await stat(join(directory, name)).then(() => true, error => {
    if (error.code !== "ENOENT") throw error;
    return false;
  })) return t.skip("filesystem coalesces canonically equivalent names");
  await writeFile(join(directory, name), "canonical file");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await page.getByRole("button", { name: "断开连接", exact: true }).waitFor();
  await page.getByRole("button", { name: "工作区", exact: true }).click();
  await page.locator('#table[data-view="workspace"]:not([aria-busy])').waitFor();
  const result = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "search_workspace");
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  await search.fill(".txt");
  await search.press("Enter");
  const response = await result;
  assert.equal(response.status(), 200);
  assert.deepEqual((await response.json()).entries.filter(entry => entry.path.startsWith("disk0/") &&
    [name, alternate].includes(entry.path.split("/").at(-1))).map(entry => entry.path), [`disk0/${name}`]);
  await page.locator("#rows").getByRole("button", { name, exact: true }).waitFor();
  assert.equal(await readFile(join(directory, alternate), "utf8"), "separate local file");
});

test("workspace filename search can open a local file while another is uploading", { timeout: 30_000 }, async t => {
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  let armed = false;
  const fixture = await startFixture(t, {
    recordOpens: true,
    async observeServer(request) {
      if (armed && request.method === "POST" && request.url === "/containers") {
        entered.resolve();
        await release.promise;
      }
    },
  });
  const { browser, entrance, folder, mirror, root } = fixture;
  const upload = "上传中.txt";
  const draft = "NearbyDraft.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, folder, upload), "ordinary upload contents");
  await mkdir(join(mirror, "其他文档"));
  const local = join(mirror, "其他文档", draft);
  await writeFile(local, "unrelated local content");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  try {
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await button("工作区").click();
    await button("disk0").click();
    await button("资料").click();
    const submit = page.getByRole("row").filter({ has: button(upload) })
      .getByRole("button", { name: "提交", exact: true });
    armed = true;
    await submit.click();
    await entered.promise;

    const search = page.waitForResponse(response => response.url().endsWith("/api") &&
      response.request().postDataJSON().action === "search_workspace");
    await page.getByRole("searchbox", { name: "搜索文件名" }).fill("NearbyDraft");
    assert.equal((await search).status(), 200);
    const opened = page.waitForResponse(response => response.url().endsWith("/api") &&
      response.request().postDataJSON().action === "open");
    await button(draft).click();
    assert.equal((await opened).status(), 200);
    for (let attempt = 0; attempt < 100; attempt++) {
      if (await readFile(join(root, "opened"), "utf8").catch(() => null) === local) break;
      await delay(20);
    }
    assert.equal(await readFile(join(root, "opened"), "utf8"), local);
    assert.ok(await page.getByRole("dialog").isHidden());

    release.resolve();
    await page.getByText(/已提交 v1/).waitFor();
    const listing = await fixture.cliAsync(mirror, "ls", "/" + folder);
    assert.ok(listing.containers.some(file => file.name === upload));
  } finally {
    release.resolve();
  }
});

test("batch completion runs a queued workspace search only once", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, data } = await startFixture(t);
  const draft = "待提交文件.txt";
  const match = "LocalPlan.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(mirror, folder, draft), "ordinary draft contents");
  await mkdir(join(mirror, "别处"));
  await writeFile(join(mirror, "别处", match), "local plan");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  await page.clock.install();
  const button = name => page.getByRole("button", { name, exact: true });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await page.locator("#rows").getByRole("button", { name: "disk0", exact: true }).click();
  await button("资料").click();
  await button(draft).waitFor();
  const { response, release } = await holdApiResponse(page, request => request.action === "commit_directory",
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    await button("提交当前目录").click();
    const { status, body } = await response;
    assert.equal(status, 200);
    assert.equal(body.committed, 1);
    assert.equal(await readFile(join(data, folder, draft, "v000001", draft), "utf8"), "ordinary draft contents");

    await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
    await search.fill("LocalPlan");
    const searched = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "search_workspace");
    release();
    assert.equal((await searched).status(), 200);
    await page.clock.runFor(180);
    await page.clock.resume();

    await page.getByText("已提交 1 项。", { exact: true }).waitFor();
    await button(match).waitFor();
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.deepEqual(requests("search_workspace"), [{ action: "search_workspace", query: "LocalPlan" }]);
    assert.equal(await search.inputValue(), "LocalPlan");
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "资料");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("search closes history for a file outside the results, including delayed details", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const name = "项目计划.txt";
  await writeFile(join(source, folder, name), "a different file");
  fixture.cli(source, "commit", folder + "/" + name);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const selected = button(file.name);
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const details = page.locator("#details");
  const tags = page.locator("#edit-tags");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await selected.click();
  await fileDetails(page, file.name).waitFor();
  await search.fill(name);
  await selected.waitFor({ state: "hidden" });
  await details.waitFor({ state: "hidden" });
  assert.ok(await tags.isDisabled());

  await search.fill("");
  const link = await selected.elementHandle();
  const { response, release } = await holdApiResponse(page,
    request => request.action === "detail" && request.id === file.container_id);
  try {
    await selected.click();
    assert.equal(await response, 200);
    await search.fill(name);
    await selected.waitFor({ state: "hidden" });
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), link);
    assert.ok(await details.isHidden());
    assert.ok(await tags.isDisabled());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function openFilteredTagEditor(t) {
  const tag = "待处理";
  const query = "件";
  let rejectListing = false;
  const fixture = await startFixture(t, { observeServer(request, response) {
    const url = new URL(request.url, "http://localhost");
    if (rejectListing && request.method === "GET" && url.pathname === "/containers" &&
        url.searchParams.get("tag") === tag && url.searchParams.get("q") === query) {
      rejectListing = false;
      response.writeHead(503, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ message: "fixture: listing temporarily unavailable" }));
    }
  } });
  const { browser, entrance, folder, mirror, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  await fixture.cliAsync(source, "patch", file.container_id, "--tags", tag);
  await fixture.cliAsync(mirror, "checkout", file.container_id);
  const name = "附件.txt";
  await writeFile(join(source, folder, name), "independent matching file");
  const { data: { container: other } } = await fixture.cliAsync(source, "commit", folder + "/" + name, "--tag", tag);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = id => page.locator(`#rows tr[data-row-key="${id}"]`);
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  const filter = page.getByRole("textbox", { name: "按标签筛选" });
  const history = fileDetails(page, file.name);
  const edit = page.locator("#edit-tags");
  const dialog = page.getByRole("dialog");
  const reply = action => page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === action);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await search.fill(query);
  const filtered = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().filter?.tag === tag);
  await filter.fill(tag);
  assert.equal((await filtered).status(), 200);
  await row(file.container_id).getByRole("button", { name: file.name, exact: true }).click();
  await history.getByText("v1", { exact: true }).waitFor();
  await edit.click();
  const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔" });
  const save = dialog.getByRole("button", { name: "保存", exact: true });
  return { page, button, row, search, filter, history, edit, dialog, reply, tags, save, tag, query, file, other, mirror, folder,
    failListing: () => { rejectListing = true; } };
}

async function checkSavedTagsWithoutListing(t, staysInFilter) {
  const { page, button, row, search, filter, history, edit, dialog, reply, tags, save, tag, query, file, other, mirror, folder,
    failListing } = await openFilteredTagEditor(t);
  const saved = staysInFilter ? ["已归档", tag] : ["已归档"];
  await tags.fill(saved.join(","));
  failListing();
  const written = reply("patch");
  const read = reply("list");
  await save.click();
  assert.deepEqual((await (await written).json()).container.tags, saved);
  assert.equal((await read).status(), 503);
  await dialog.waitFor({ state: "hidden" });
  if (staysInFilter) {
    assert.equal(await row(file.container_id).locator(".tag-pills").getAttribute("title"), saved.join(", "));
    assert.ok(await history.getByText("v1", { exact: true }).isVisible());
    await edit.click();
    assert.equal(await tags.inputValue(), saved.join(","));
    return;
  }
  assert.ok(await history.isHidden());
  assert.ok(await edit.isDisabled());
  assert.equal(await row(file.container_id).count(), 0);
  assert.equal(await row(other.container_id).count(), 1);
  assert.equal(await page.locator("#count").textContent(), "1 项");
  assert.equal(await search.inputValue(), query);
  assert.equal(await filter.inputValue(), tag);
  const reloaded = reply("list");
  await button("刷新").click();
  assert.equal((await reloaded).status(), 200);
  await row(other.container_id).waitFor();
  assert.equal(await row(file.container_id).count(), 0);
  assert.equal(await readFile(join(mirror, folder, file.name), "utf8"), "published content");
}

test("saving a removed filter tag drops its row and history when the list cannot refresh", { timeout: 30_000 },
  t => checkSavedTagsWithoutListing(t, false));
test("saving tags keeps the row and next editor current when the list cannot refresh", { timeout: 30_000 },
  t => checkSavedTagsWithoutListing(t, true));

test("a delayed older tag save cannot overwrite a newer merged receipt", { timeout: 30_000 }, async t => {
  const { page, row, edit, dialog, reply, tags, save, tag, file, history, failListing } = await openFilteredTagEditor(t);
  const older = "旧标签";
  const held = await holdApiResponse(page, ({ action, patch }) => action === "patch" && patch.tags.includes(older),
    response => response.json());
  try {
    const finish = await watchDialogSubmit(page);
    await tags.fill([older, tag].join(","));
    await save.click();
    assert.deepEqual((await held.response).container.tags, [older, tag].sort());
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });

    await edit.click();
    const saved = ["已归档", tag, older].sort();
    await tags.fill(["已归档", tag].join(","));
    const written = reply("patch");
    await save.click();
    assert.deepEqual((await (await written).json()).container.tags, saved);
    await dialog.waitFor({ state: "hidden" });

    failListing();
    const read = reply("list");
    held.release();
    assert.equal((await read).status(), 503);
    await finish();
    assert.equal(await row(file.container_id).locator(".tag-pills").getAttribute("title"), saved.join(", "));
    assert.ok(await history.getByText("v1", { exact: true }).isVisible());
  } finally {
    held.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("editing tags preserves allowed punctuation and both edge spaces", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, source } = fixture;
  const name = "标签.txt";
  const tag = " 资料・审阅 ";
  const path = folder + "/" + name;
  await writeFile(join(source, path), "tagged content");
  fixture.cli(source, "commit", path, "--tag", tag);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const save = async () => {
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
  };
  const tags = () => fixture.list("/" + folder).find(item => item.name === name).tags;
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(name).click();
  await page.locator("#edit-tags").click();
  const field = dialog.locator("input[name=tags]");
  assert.equal(await field.inputValue(), tag);
  await field.fill(`${tag},か\u3099`);
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await dialog.getByRole("alert").getByText(/invalid_name/).waitFor();
  assert.equal(await field.inputValue(), `${tag},か\u3099`);
  assert.deepEqual(tags(), [tag]);
  await field.fill(`${tag},备忘`);
  await save();
  assert.deepEqual(new Set(tags()), new Set([tag, "备忘"]));
  await page.locator("#edit-tags").click();
  await field.fill("备忘");
  await save();
  assert.deepEqual(tags(), ["备忘"]);
});

test("synchronizing a batch reports both updated files and retained local changes", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [first] = fixture.list("/" + folder);
  const secondPath = folder + "/第二个文件.txt";
  await writeFile(join(source, secondPath), "before sync");
  const { data: second } = fixture.cli(source, "commit", secondPath);
  for (const id of [first.container_id, second.container.container_id]) fixture.cli(mirror, "checkout", id);
  await writeFile(join(mirror, folder, first.name), "unsaved local change");
  await fixture.updateOriginal("other server version");
  await writeFile(join(source, secondPath), "after sync");
  fixture.cli(source, "commit", secondPath);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("同步已追踪").click();
  await page.getByText("已同步 1 项到本地工作区，已保留 1 项本地修改。", { exact: true }).waitFor();
  assert.equal(await readFile(join(mirror, folder, first.name), "utf8"), "unsaved local change");
  assert.equal(await readFile(join(mirror, secondPath), "utf8"), "after sync");
});

test("refresh removes obsolete ignore warnings but retains warnings for other folders", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const other = "disk0/其他资料";
  await mkdir(join(source, other));
  const path = other + "/文件.txt";
  await writeFile(join(source, path), "a second tracked file");
  fixture.cli(source, "commit", path);
  await rm(join(mirror, folder, ".zxsignore"));
  for (const directory of [folder, other]) {
    const [file] = fixture.list("/" + directory);
    fixture.cli(mirror, "checkout", file.container_id);
    await writeFile(join(mirror, directory, ".zxsignore"), "marker overlaps a tracked file");
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  await page.goto(entrance.href);
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  const warning = page.locator("#bundle-warning");
  const first = warning.getByText("已忽略 disk0/资料 中的 .zxsignore。", { exact: false });
  const second = warning.getByText("已忽略 disk0/其他资料 中的 .zxsignore。", { exact: false });
  await first.waitFor();
  await button("同步已追踪").click();
  await second.waitFor();
  await rm(join(mirror, folder, ".zxsignore"));
  await button("刷新").click();
  await first.waitFor({ state: "hidden" });
  assert.ok(await second.isVisible());
});

async function checkLateSync(t, failure = null, changeWorkspace = true) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  const synchronized = "contents synchronized in the first workspace";
  fixture.cli(mirror, "checkout", file.container_id);
  if (!failure) await fixture.updateOriginal(synchronized);
  const other = join(root, "第二个工作区");
  const otherFile = join(other, "disk0", "保持.txt");
  await mkdir(join(other, "disk0"), { recursive: true });
  await writeFile(otherFile, "independent content");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  const sync = button("同步已追踪");
  const disk = page.locator("#rows").getByRole("button", { name: "disk0", exact: true });
  const dialog = page.getByRole("dialog");
  const warning = page.locator("#bundle-warning");
  await disk.waitFor();
  if (failure === 502) {
    await fixture.stopServer();
    await sync.click();
    await dialog.getByRole("heading", { name: "操作失败", exact: true }).waitFor();
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
  }
  if (failure === 401) await fixture.restart("different-fixture-password");
  const { response, release } = await holdApiResponse(page, request => request.action === "sync");
  try {
    await sync.click();
    assert.equal(await response, failure ?? 200);
    assert.equal(await readFile(join(mirror, folder, file.name), "utf8"), failure ? "published content" : synchronized);
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    const draft = join(root, "尚未保存的草稿");
    if (changeWorkspace) {
      await path.fill(other);
      await button("保存").click();
      await button("第二个工作区").waitFor();
      await disk.waitFor();
      assert.ok(await warning.isHidden());
      assert.equal(await sync.isDisabled(), false, "work in the previous workspace must not block this toolbar");
    } else await path.fill(draft);
    const listings = requests("browse_workspace").length;
    release();
    await page.waitForFunction(() => !document.getElementById("sync").hasAttribute("aria-busy"));
    if (changeWorkspace) {
      assert.equal(await page.locator("#form-dialog").getAttribute("open"), null,
        "a sync error from the old workspace must not open a dialog");
      assert.ok(await warning.isHidden());
    } else {
      assert.equal(await path.inputValue(), draft);
      assert.ok(await dialog.getByRole("alert").isHidden());
    }
    assert.ok(await page.locator("#notice").isHidden());
    assert.equal(requests("browse_workspace").length, listings);
    assert.equal(await readFile(otherFile, "utf8"), "independent content");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a late sync response leaves the new workspace's warnings and list alone", { timeout: 30_000 },
  t => checkLateSync(t));
test("a late sync failure does not open a dialog in the new workspace", { timeout: 30_000 },
  t => checkLateSync(t, 502));
test("a late sync failure does not add an error to a newer form in the same workspace", { timeout: 30_000 },
  t => checkLateSync(t, 502, false));
test("a late sync authentication failure keeps the newer workspace form intact", { timeout: 30_000 },
  t => checkLateSync(t, 401, false));

test("a late sync report with file issues leaves a newer form alone", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, "unsubmitted local edits");
  fixture.cli(source, "patch", file.container_id, "--name", "远端改名.txt");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const alert = dialog.getByRole("alert");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  const sync = button("同步已追踪");
  await sync.click();
  const issue = `${folder}/${file.name} — 内容已改变，请先提交或备份再移动`;
  await alert.getByText(issue, { exact: true }).waitFor();
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });

  const { response, release } = await holdApiResponse(page, request => request.action === "sync",
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    await sync.click();
    const { status, body } = await response;
    assert.equal(status, 200);
    assert.equal(body.issues[0].path, folder + "/" + file.name);
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    const draft = join(root, "尚未保存的草稿");
    await path.fill(draft);
    release();
    await page.waitForFunction(() => !document.getElementById("sync").hasAttribute("aria-busy"));
    assert.equal(await path.inputValue(), draft);
    assert.ok(await alert.isHidden());
    assert.ok(await page.locator("#notice").isHidden());
    assert.equal(await readFile(local, "utf8"), "unsubmitted local edits");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("workspace synchronization reports missing remote files from the parent view", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const path = `${folder}/${file.name}`;
  fixture.cli(mirror, "checkout", file.container_id);
  fixture.cli(source, "recycle", "move", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("同步已追踪").click();
  await page.getByText("1 项远端不可用。", { exact: true }).waitFor();
  await button("disk0").click();
  await button("资料").click();
  await page.getByText("远端当前不可用", { exact: true }).waitFor();
  assert.equal(await readFile(join(mirror, path), "utf8"), "published content");
  const local = button(file.name);
  const trigger = await local.elementHandle();
  await local.click();
  await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
  assert.deepEqual(requests("open"), [{ action: "open", path }]);
  if (await page.locator("#form-dialog").evaluate(element => element.open)) {
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
  }
  assert.equal(fixture.cli(mirror, "status").entries.find(item => item.path === path).container_id, file.container_id);

  await button("解除追踪").click();
  await dialog.getByRole("heading", { name: "解除追踪", exact: true }).waitFor();
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });

  await rm(join(mirror, path));
  await button("刷新").click();
  await page.waitForFunction(() => !document.getElementById("refresh").hasAttribute("aria-busy"));
  await local.click();
  await dialog.getByRole("heading", { name: "解除追踪", exact: true }).waitFor();
  assert.equal(requests("open").length, 1);
});

async function checkMissingWorkspaceFile(t, action) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const path = `${folder}/${file.name}`;
  const local = join(mirror, path);
  const draft = "unsubmitted content to preserve";
  const submitting = action === "commit";
  const deleting = action === "sync_delete";
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  if (submitting) await writeFile(local, draft);
  else await rm(local);
  fixture.cli(source, "recycle", "move", file.container_id);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = page.getByRole("row").filter({ has: button(file.name) });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await row.getByText(submitting ? "有本地修改" : "本地缺失", { exact: true }).waitFor();
  const browses = requests("browse_workspace").length;

  const label = { checkout: "重新检出", commit: "提交", sync_delete: "同步删除" }[action];
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === action);
  await row.getByRole("button", { name: label, exact: true }).click();
  if (deleting) await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
  assert.equal((await response).status(), 404);
  await dialog.getByRole("alert").getByText(/远端文件当前不可用/).waitFor();
  await dialog.getByRole("button", { name: deleting ? "取消" : "关闭", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  const tracked = fixture.cli(mirror, "status").entries.find(entry => entry.container_id === file.container_id);
  assert.ok(tracked.remote_missing);
  assert.ok(await row.getByText("远端当前不可用", { exact: true }).isVisible());
  assert.ok(await row.getByRole("button", { name: "解除追踪", exact: true }).isVisible());
  assert.ok(await row.getByRole("button", { name: "重新检出", exact: true }).isHidden());
  assert.ok(await row.getByRole("button", { name: "同步删除", exact: true }).isHidden());
  assert.ok(await row.getByRole("button", { name: "提交", exact: true }).isHidden());
  assert.equal(requests("browse_workspace").length, browses + 1);
  assert.equal(requests(action).length, 1);
  if (submitting) assert.equal(await readFile(local, "utf8"), draft);
  assert.equal(fixture.cli(source, "recycle", "ls").entries[0].container.container_id, file.container_id);
}

test("re-checkout of a remotely recycled file refreshes missing workspace actions", { timeout: 30_000 },
  t => checkMissingWorkspaceFile(t, "checkout"));
test("commit of a remotely recycled file refreshes missing workspace actions", { timeout: 30_000 },
  t => checkMissingWorkspaceFile(t, "commit"));
test("sync-delete of a remotely recycled file refreshes missing workspace actions", { timeout: 30_000 },
  t => checkMissingWorkspaceFile(t, "sync_delete"));

test("synchronizing an empty server directory reports success", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, mirror, source } = fixture;
  const directory = "disk0/空目录";
  fixture.cli(source, "mkdir", "/" + directory);
  const local = join(mirror, directory);
  await assert.rejects(stat(local), { code: "ENOENT" });

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("空目录").click();
  await button("同步此目录").click();
  await page.getByText("目录已同步。", { exact: true }).waitFor();
  assert.ok((await stat(local)).isDirectory());
});

for (const removed of [false, true]) {
  test(`empty directory sync reports its original folder was ${removed ? "removed" : "moved"}`, { timeout: 30_000 }, async t => {
    const directory = "disk0/空目录";
    const folder = "/" + directory;
    const destination = "/disk0/移动后的目录";
    let armed = false;
    let changed = false;
    let fixture;
    fixture = await startFixture(t, { async observeServer(request) {
      const url = new URL(request.url, "http://localhost");
      if (armed && !changed && request.method === "GET" && url.pathname === "/containers" &&
          url.searchParams.get("recursive") === "true" && url.searchParams.get("folder") === folder) {
        changed = true;
        if (removed) await fixture.cliAsync(fixture.source, "rmdir", folder, "--recursive");
        else await fixture.cliAsync(fixture.source, "mv-folder", folder, destination);
      }
    } });
    const { browser, entrance, mirror, source } = fixture;
    await fixture.cliAsync(source, "mkdir", folder + "/子目录");
    const local = join(mirror, directory);
    const page = await browser.newPage();
    page.setDefaultTimeout(8_000);
    const button = name => page.getByRole("button", { name, exact: true });
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await button("disk0").click();
    await button("空目录").click();
    await button("子目录").waitFor();

    const synced = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "sync");
    const missing = page.waitForResponse(reply => reply.url().endsWith("/api") && reply.status() === 404 &&
      reply.request().postDataJSON().action === "list");
    armed = true;
    await button("同步此目录").click();
    const { updated, current, issues } = await (await synced).json();
    await missing;
    assert.ok(changed);
    assert.deepEqual([updated, current, issues], [0, 0, []]);
    assert.ok((await stat(join(local, "子目录"))).isDirectory());
    await page.locator("#notice").getByText("同步已完成，原目录已不可用。", { exact: true }).waitFor();
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "根目录");
  });
}

test("leaving an empty directory during sync does not imply its remote path disappeared", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, source } = fixture;
  const folder = "/disk0/自行离开的目录";
  fixture.cli(source, "mkdir", folder);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("自行离开的目录").click();
  const pending = await holdApiResponse(page, request => request.action === "sync");
  try {
    await button("同步此目录").click();
    assert.equal(await pending.response, 200);
    fixture.cli(source, "rmdir", folder);
    await button("工作区").click();
    await button("同步已追踪").waitFor();
    pending.release();
    await page.locator("#notice").getByText("目录已同步。", { exact: true }).waitFor();
  } finally {
    pending.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkDirectorySyncPageFailure(t, changePassword) {
  const password = "different-fixture-password";
  let fixture;
  let syncing = false;
  let interrupted = false;
  let outage = false;
  const pages = [];
  const payloads = [];
  fixture = await startFixture(t, { async observeServer(request, response) {
    if (!syncing || request.method !== "GET") return;
    if (request.url.endsWith("/payload")) payloads.push(request.url);
    const url = new URL(request.url, "http://localhost");
    if (url.pathname !== "/containers") return;
    if (url.searchParams.get("recursive") === "true") {
      const cursor = url.searchParams.get("cursor");
      pages.push(cursor);
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
      if (cursor && !interrupted) {
        interrupted = true;
        if (changePassword) {
          await fixture.restart(password);
          return;
        }
        outage = true;
      }
    }
    if (outage) {
      response.writeHead(502, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ message: "temporary inventory outage" }));
    }
  } });
  const { browser, entrance, endpoint, folder, mirror, source } = fixture;
  const first = "A-first.txt";
  const remaining = "原件.txt";
  const path = `${folder}/${first}`;
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, path), "first page contents");
  const { data: { container } } = await fixture.cliAsync(source, "commit", path);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  const openScope = async () => {
    await row("disk0").click();
    await row("资料").click();
    await row(first).waitFor();
  };
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await openScope();
  const listings = requests("list").length;
  const sessions = requests("session").length;
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "sync");
  syncing = true;
  await button("同步此目录").click();
  const partial = await response;
  assert.equal(partial.status(), 200);
  const report = await partial.json();
  assert.equal(report.updated, 1);
  assert.deepEqual(report.issues.map(issue => issue.path), ["/" + folder]);
  const status = changePassword ? /HTTP 401/ : /HTTP 502/;
  assert.match(report.issues[0].reason, status);
  await dialog.getByRole("alert").getByText(/已同步 1 项到本地工作区/).waitFor();
  await page.waitForFunction(() => !document.getElementById("sync").hasAttribute("aria-busy"));
  assert.match(await dialog.getByRole("alert").textContent(), status);
  assert.equal(requests("list").length, listings);
  assert.equal(requests("session").length, sessions);
  assert.equal(pages.length, 2);
  assert.equal(pages[0], null);
  assert.ok(pages[1]);
  assert.deepEqual(payloads, [`/containers/${container.container_id}/versions/1/payload`]);
  assert.equal(await readFile(join(mirror, path), "utf8"), "first page contents");
  await assert.rejects(stat(join(mirror, folder, remaining)), { code: "ENOENT" });

  outage = false;
  if (changePassword) {
    await closePartialReport(page, endpoint);
    assert.equal(requests("session").length, sessions + 1);
  } else {
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    assert.equal(await page.locator("#server").textContent(), endpoint);
    assert.equal(requests("session").length, sessions);
  }
  await button("工作区").click();
  await page.getByRole("searchbox", { name: "搜索文件名" }).fill(first);
  await row(first).waitFor();
  assert.equal(requests("sync").length, 1);
  if (changePassword) await reconnectForSync(page, endpoint, password);
  await button("文件").click();
  await openScope();
  await button("同步此目录").click();
  await page.getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
  assert.equal(payloads.length, 2);
  assert.notEqual(payloads[0], payloads[1]);
  assert.equal(await readFile(join(mirror, path), "utf8"), "first page contents");
  assert.equal(await readFile(join(mirror, folder, remaining), "utf8"), "published content");
}

test("directory sync retains completed files when a later page loses authentication", { timeout: 30_000 },
  t => checkDirectorySyncPageFailure(t, true));
test("directory sync shows partial progress after a later inventory page returns 502", { timeout: 30_000 },
  t => checkDirectorySyncPageFailure(t, false));

async function checkPostSyncRefreshFailure(t, moved) {
  let failedDetail;
  const fixture = await startFixture(t, { secondFolder: moved, observeServer: moved ? undefined : (request, response) => {
    if (request.method !== "GET" || request.url !== failedDetail) return;
    response.writeHead(502, { "Content-Type": "application/json" });
    response.end(JSON.stringify({ message: "fixture history refresh unavailable" }));
  } });
  const { browser, entrance, folder, mirror, source } = fixture;
  const { containers: [file] } = await fixture.cliAsync(source, "ls", "/" + folder);
  const path = `${folder}/另一个文件.txt`;
  const updated = "second published version";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, path), "first published version");
  const { data: { container } } = await fixture.cliAsync(source, "commit", path);
  await fixture.cliAsync(mirror, "checkout", file.container_id);
  await fixture.cliAsync(mirror, "checkout", container.container_id);
  await writeFile(join(source, path), updated);
  await fixture.cliAsync(source, "commit", path);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const history = fileDetails(page, file.name);
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await history.waitFor();

  const before = moved && await holdApiResponse(page,
    request => request.action === "list" && request.filter.folder === "/" + folder);
  if (!moved) failedDetail = `/containers/${file.container_id}`;
  const replyTo = (action, status) => page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.status() === status && reply.request().postDataJSON().action === action);
  try {
    const synced = replyTo("sync", 200);
    const ignored = moved ? replyTo("list", 404) : replyTo("detail", 502);
    await button("同步此目录").click();
    assert.equal((await (await synced).json()).updated, 1);
    assert.equal(await readFile(join(mirror, path), "utf8"), updated);
    if (before) {
      assert.equal(await before.response, 200);
      const destination = "/disk1/其他客户端移动";
      await fixture.cliAsync(source, "mv-folder", "/" + folder, destination);
      const { containers } = await fixture.cliAsync(source, "ls", destination);
      const movedFile = containers.find(entry => entry.name === file.name);
      assert.ok(movedFile);
      assert.equal(movedFile.container_id, file.container_id);
      assert.equal(await readFile(join(mirror, path), "utf8"), updated);
      before.release();
    }
    await ignored;
    await page.locator("#notice").getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
    assert.ok(await dialog.isHidden());
    assert.equal(requests("sync").length, 1);
    if (moved) {
      assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), "根目录");
      assert.ok(await history.isHidden());
    } else {
      assert.ok(await history.isVisible());
      await button("刷新").click();
      await dialog.getByRole("alert").getByText(/fixture history refresh unavailable/).waitFor();
    }
  } finally {
    if (before) {
      before.release();
      await page.unrouteAll({ behavior: "wait" });
    }
  }
}

test("a successful directory sync keeps its result when another client moves the folder during refresh", { timeout: 30_000 },
  t => checkPostSyncRefreshFailure(t, true));
test("a successful directory sync survives an optional history refresh failure", { timeout: 30_000 },
  t => checkPostSyncRefreshFailure(t, false));

test("directory sync refreshes the displayed current version without rechecking the session", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const path = folder + "/" + file.name;
  await rm(join(mirror, folder, ".zxsignore"));
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = page.getByRole("row").filter({ has: button(file.name) });
  const details = page.locator("#details");
  const current = details.locator(".version[data-current=true]");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await current.getByText("v1", { exact: true }).waitFor();
  const initialSessions = requests("session");

  const latest = "latest published content";
  await fixture.updateOriginal(latest);
  await button("同步此目录").click();
  await page.getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
  assert.equal(await row.getByText("v2", { exact: true }).count(), 1);
  assert.equal(await readFile(join(mirror, path), "utf8"), latest);
  assert.equal(await current.getByText("v2", { exact: true }).count(), 1, "details must mark v2 as current");
  assert.equal(await details.locator(".version[data-current=false]").getByText("v1", { exact: true }).count(), 1);
  assert.deepEqual(requests("session"), initialSessions);

  await current.getByRole("button", { name: "恢复到工作区", exact: true }).click();
  await page.getByText(/已恢复 v2 到工作区/).waitFor();
  assert.deepEqual(requests("checkout").map(({ id, version }) => [id, version]), [[file.container_id, 2]]);
  assert.equal(await readFile(join(mirror, path), "utf8"), latest);
  const entry = fixture.cli(mirror, "status").entries.find(entry => entry.path === path);
  assert.deepEqual([entry.version, entry.state], [2, "clean"]);
});

test("completing a workspace submission updates the open current version in Files", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  const updated = "just committed from the workspace";
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, updated);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const fileRow = page.getByRole("row").filter({ has: button(file.name) });
  const current = page.locator('.history-list .version[data-current="true"]');
  const version = (element, number) => element.getByText(`v${number}`, { exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();

  const pending = Promise.withResolvers();
  const gate = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "commit") {
      pending.resolve();
      await gate.promise;
    }
    await route.continue();
  });
  try {
    await fileRow.getByRole("button", { name: "提交", exact: true }).click();
    await pending.promise;
    await button("文件").click();
    await row("disk0").click();
    await row("资料").click();
    await row(file.name).click();
    await version(current, 1).waitFor();
    const details = requests("detail").length;

    gate.resolve();
    await page.getByText("已提交 v2。", { exact: true }).waitFor();
    assert.ok(await version(fileRow, 2).isVisible());
    assert.ok(await version(current, 2).isVisible());
    assert.equal(requests("detail").length, details + 1);

    await current.getByRole("button", { name: "恢复到工作区", exact: true }).click();
    await page.getByText(/已恢复 v2 到工作区/).waitFor();
    assert.deepEqual(requests("checkout").map(request => request.version), [2]);
    assert.equal(await readFile(local, "utf8"), updated);
  } finally {
    gate.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("directory sync and history restoration preserve the ignore rules of a local bundle", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const bundle = "disk0/项目.ZIP";
  const local = join(mirror, bundle);
  const privateName = "private.local";
  const privateContents = "kept only in this workspace";
  const child = bundle + "/远端子目录";
  const remoteName = "原件.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await mkdir(local);
  assert.equal(fixture.cli(mirror, "init-bundle", bundle), bundle);
  await writeFile(join(local, ".zxsignore"), privateName + "\n");
  await writeFile(join(local, privateName), privateContents);
  await mkdir(join(source, child), { recursive: true });
  await writeFile(join(source, child, remoteName), "other workspace contents");
  fixture.cli(source, "commit", child + "/" + remoteName);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  const synchronized = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "sync");
  await button("同步此目录").click();
  const syncReport = await (await synchronized).json();
  assert.ok(syncReport.issues.some(issue => issue.path === bundle && /目录包/.test(issue.reason)));
  const warning = dialog.getByRole("alert");
  await warning.getByText(/目录包/).waitFor();
  assert.match(await warning.textContent(), /disk0\/项目\.ZIP/);
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await assert.rejects(stat(join(mirror, child, remoteName)), { code: "ENOENT" });
  assert.equal(await readFile(join(mirror, folder, remoteName), "utf8"), "published content");

  await button("项目.ZIP").click();
  await button("远端子目录").click();
  await button(remoteName).click();
  await button("恢复到工作区").click();
  await warning.getByText(/目录包/).waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await assert.rejects(stat(join(mirror, child, remoteName)), { code: "ENOENT" });

  await button("工作区").click();
  await button("disk0").click();
  const submitted = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "commit_directory");
  await button("提交当前目录").click();
  const report = await (await submitted).json();
  assert.equal(report.committed, 0);
  assert.ok(report.issues.some(issue => issue.path === bundle));
  assert.deepEqual(fixture.list("/" + bundle), []);
  assert.deepEqual(fixture.list("/" + child).map(file => file.name), [remoteName]);
  assert.equal(await readFile(join(local, privateName), "utf8"), privateContents);
  assert.equal(await readFile(join(local, ".zxsignore"), "utf8"), privateName + "\n");
});

test("bundle initialization preserves .ZIP and submission reports a removed suffix", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, mirror } = fixture;
  const name = "大写后缀.ZIP";
  const original = join(mirror, "disk0", name);
  const renamed = join(mirror, "disk0", "大写后缀");
  await mkdir(original);
  await writeFile(join(original, "成员.txt"), "packed member");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });

  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row(name).click();
  await button("创建 .zxsignore").click();
  await row(".zxsignore").waitFor();
  await page.locator("#crumbs").getByRole("button", { name, exact: true }).waitFor();
  assert.ok(await dialog.isHidden());
  assert.ok((await stat(join(original, ".zxsignore"))).isFile());
  await assert.rejects(stat(original + ".zip"), { code: "ENOENT" });

  await button("提交目录包").click();
  await dialog.getByRole("button", { name: "提交", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await rename(original, renamed);
  await page.locator("#crumbs").getByRole("button", { name: "disk0", exact: true }).click();
  await row("大写后缀").click();
  await button("提交目录包").click();
  await dialog.getByRole("button", { name: "提交", exact: true }).click();
  await dialog.getByRole("alert").getByText(/目录包.*\.zip/).waitFor();
  assert.deepEqual(fixture.list("/disk0").map(file => [file.name, file.latest_version]), [[name, 1]]);
  assert.equal(await readFile(join(renamed, "成员.txt"), "utf8"), "packed member");
});

async function checkBundleNavigation(t, enterChild) {
  const fixture = await startFixture(t);
  const name = "等待改名";
  const child = "子目录";
  const member = "成员.txt";
  const original = join(fixture.mirror, "disk0", name);
  await mkdir(join(original, child), { recursive: true });
  await writeFile(join(original, child, member), "packed member");
  const page = await fixture.browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  await page.goto(fixture.entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row(name).click();

  let captured;
  let resume;
  const pending = new Promise(resolve => { captured = resolve; });
  const gate = new Promise(resolve => { resume = resolve; });
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action === "init_bundle") {
      captured();
      await gate;
    }
    await route.continue();
  });
  try {
    await button("创建 .zxsignore").click();
    await pending;
    await (enterChild ? row(child) : crumb("disk0")).click();
    await row(enterChild ? member : name).waitFor();
    resume();
    if (enterChild) {
      await crumb(name + ".zip").waitFor();
      await row(member).waitFor();
    } else {
      await row(name + ".zip").waitFor();
      assert.ok(await row(name).isHidden());
    }
    assert.equal(await crumb(enterChild ? child : "disk0").getAttribute("aria-current"), "location");
    await page.getByText("已创建 .zxsignore。", { exact: true }).waitFor();
    assert.equal(await readFile(join(original + ".zip", child, member), "utf8"), "packed member");
    await assert.rejects(stat(original), { code: "ENOENT" });
  } finally {
    resume();
    await page.unroute("**/api");
  }
}

test("bundle initialization refreshes the parent when the user has already returned there", { timeout: 30_000 },
  t => checkBundleNavigation(t, false));
test("bundle initialization keeps a browsed child at the renamed path", { timeout: 30_000 },
  t => checkBundleNavigation(t, true));

test("bundle initialization keeps a workspace search entered before its response", { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror } = await startFixture(t);
  const name = "文档包";
  const directory = `disk0/${name}`;
  const bundle = directory + ".zip";
  const member = "目录包正文.txt";
  const match = "跨目录的计划.txt";
  await mkdir(join(mirror, directory));
  await mkdir(join(mirror, "别处"));
  await writeFile(join(mirror, directory, member), "bundle document");
  await writeFile(join(mirror, "别处", match), "local plan outside current folder");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  const search = page.getByRole("searchbox", { name: "搜索文件名" });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row(name).click();
  await row(member).waitFor();
  const { response, release } = await holdApiResponse(page, request => request.action === "init_bundle",
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    await button("创建 .zxsignore").click();
    assert.deepEqual(await response, { status: 200, body: { path: bundle } });
    assert.ok((await stat(join(mirror, bundle, ".zxsignore"))).isFile());
    await search.fill("跨目录的计划");
    await row(match).waitFor();
    release();

    await page.getByText("已创建 .zxsignore。", { exact: true }).waitFor();
    assert.equal(await crumb(name + ".zip").getAttribute("aria-current"), "location");
    assert.equal(await search.inputValue(), "跨目录的计划");
    assert.ok(await row(match).isVisible());
    await search.press("Escape");
    await row(member).waitFor();
    assert.equal(await search.inputValue(), "");
    assert.equal(await crumb(name + ".zip").getAttribute("aria-current"), "location");
    assert.equal(await readFile(join(mirror, bundle, member), "utf8"), "bundle document");

    await search.fill("跨目录的计划");
    await row(match).waitFor();
    await crumb("disk0").click();
    await row(name + ".zip").waitFor();
    assert.equal(await search.inputValue(), "");
    assert.ok(await row(match).isHidden());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late bundle initialization cannot notify a different workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror, root } = await startFixture(t);
  const name = "新建目录包";
  const directory = `disk0/${name}`;
  const bundle = directory + ".zip";
  const other = join(root, "新工作区");
  await mkdir(join(mirror, directory));
  await mkdir(other);
  await writeFile(join(mirror, directory, "成员.txt"), "existing local content");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button(name).click();
  await button("成员.txt").waitFor();

  const { response, release } = await holdApiResponse(page,
    request => request.action === "browse_workspace" && request.directory === bundle);
  try {
    await button("创建 .zxsignore").click();
    assert.equal(await response, 200);
    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill(other);
    await button("保存").click();
    await crumb("新工作区").waitFor();
    await page.getByText("没有本地变更。", { exact: true }).waitFor();

    release();
    await page.waitForFunction(() => !document.getElementById("init-bundle").hasAttribute("aria-busy"));
    assert.ok((await stat(join(mirror, bundle, ".zxsignore"))).isFile());
    assert.equal(await readFile(join(mirror, bundle, "成员.txt"), "utf8"), "existing local content");
    await assert.rejects(stat(join(other, ".zxsignore")), { code: "ENOENT" });
    assert.ok(await crumb("新工作区").isVisible());
    assert.ok(await page.locator("#notice").isHidden());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late bundle refresh error leaves a newer workspace form alone", { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror, root } = await startFixture(t);
  const name = "等待新建目录包";
  const directory = `disk0/${name}`;
  const draft = join(root, "我的工作区草稿");
  await mkdir(join(mirror, directory));
  await writeFile(join(mirror, directory, "成员.txt"), "packed member");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button(name).click();
  await button("成员.txt").waitFor();

  const { response, release } = await holdApiResponse(page, request => request.action === "init_bundle");
  try {
    await button("创建 .zxsignore").click();
    assert.equal(await response, 200);
    assert.ok((await stat(join(mirror, directory + ".zip", ".zxsignore"))).isFile());
    await button("选择工作区").click();
    const field = dialog.getByRole("textbox", { name: "工作区目录" });
    await field.fill(draft);
    await page.route("**/api", route => {
      const request = route.request().postDataJSON();
      if (request.action !== "browse_workspace" || request.directory !== directory + ".zip") return route.fallback();
      return route.fulfill({ status: 502, json: { message: "fixture follow-up browse unavailable" } });
    });
    const browse = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().directory === directory + ".zip");
    release();
    assert.equal((await browse).status(), 502);
    await page.waitForFunction(() => !document.getElementById("init-bundle").hasAttribute("aria-busy"));
    assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
    assert.equal(await field.inputValue(), draft);
    assert.equal(await page.locator("#notice p").textContent(), "已创建 .zxsignore。");
    assert.ok(await dialog.getByRole("alert").isHidden());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late bundle initialization error belongs to the previous workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, mirror, root } = await startFixture(t);
  const name = "旧工作区目录";
  const other = join(root, "另一工作区");
  await mkdir(join(mirror, "disk0", name));
  await mkdir(other);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const captured = Promise.withResolvers(), gate = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action !== "init_bundle") return route.continue();
    captured.resolve();
    await gate.promise;
    await route.fulfill({ status: 502, json: { message: "old workspace fixture error" } });
  });
  try {
    await page.goto(entrance.href);
    await button("工作区").click();
    await button("disk0").click();
    await button(name).click();
    await button("创建 .zxsignore").click();
    await captured.promise;
    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill(other);
    await button("保存").click();
    await page.locator("#crumbs").getByRole("button", { name: "另一工作区" }).waitFor();
    await page.waitForFunction(() => !document.getElementById("form-dialog").open);
    const oldResponse = page.waitForResponse(reply => reply.url().endsWith("/api") &&
      reply.request().postDataJSON().action === "init_bundle");
    gate.resolve();
    assert.equal((await oldResponse).status(), 502);
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.equal(await page.locator("#form-dialog").evaluate(node => node.open && node.textContent), false);
    assert.ok(await page.locator("#notice").isHidden());
  } finally {
    gate.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkConflictDialog(t, failUpload) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(join(mirror, folder, file.name), "my local edits");
  await fixture.updateOriginal("remote revision");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) }).getByRole("button", { name: "提交", exact: true }).click();
  await dialog.getByRole("heading", { name: "提交冲突", exact: true }).waitFor();

  let captured;
  let resume;
  const pending = new Promise(resolve => { captured = resolve; });
  const gate = new Promise(resolve => { resume = resolve; });
  await page.route("**/api", async route => {
    const { action, choice } = route.request().postDataJSON();
    if (action !== "commit" || choice !== "append") return route.continue();
    if (failUpload) {
      captured();
      await gate;
      return route.continue();
    }
    const response = await route.fetch();
    captured(response.status());
    await gate;
    await route.fulfill({ response });
  });
  try {
    const append = dialog.getByRole("button", { name: "追加到最新版", exact: true });
    const uploadButton = await append.elementHandle();
    await append.click();
    if (!failUpload) assert.equal(await pending, 200);
    else await pending;
    for (const label of ["追加到最新版", "另存为新文件", "备份本地后拉取"]) {
      assert.ok(await dialog.getByRole("button", { name: label, exact: true }).isDisabled(), label);
    }
    assert.ok(await dialog.getByRole("button", { name: "取消", exact: true }).isEnabled());
    await page.keyboard.press("Escape");
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    const draft = join(root, "新工作区");
    await path.fill(draft);
    if (failUpload) await rm(join(mirror, folder, file.name));
    resume();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), uploadButton);
    assert.equal(await path.inputValue(), draft);
    assert.ok(await dialog.getByRole("alert").isHidden());
    assert.equal(fixture.list("/" + folder)[0].latest_version, failUpload ? 2 : 3);
  } finally {
    resume();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a finishing conflict upload keeps a newer dialog open", { timeout: 30_000 },
  t => checkConflictDialog(t, false));
test("a failed conflict upload does not report an error in a newer dialog", { timeout: 30_000 },
  t => checkConflictDialog(t, true));

async function checkStaleCommitTarget(t, operation) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = fixture.list("/" + folder);
  const path = folder + "/" + file.name;
  const local = join(mirror, path);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, "original unpublished draft");
  await fixture.updateOriginal("published v2");

  const handlingOnly = operation === "handling";
  const batch = operation === "batch" || handlingOnly;
  const pull = operation === "pull";
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  if (batch) {
    await button("提交当前目录").click();
    await dialog.getByRole("heading", { name: "目录提交结果", exact: true }).waitFor();
  } else {
    await page.getByRole("row").filter({ has: button(file.name) })
      .getByRole("button", { name: "提交", exact: true }).click();
    await dialog.getByRole("heading", { name: "提交冲突", exact: true }).waitFor();
  }

  let current = file;
  if (pull || handlingOnly) {
    fixture.cli(mirror, "checkout", file.container_id, "--backup");
    assert.equal(await readFile(local, "utf8"), "published v2");
  } else {
    const other = folder + "/另一个容器.txt";
    await writeFile(join(source, other), "another container v1");
    current = fixture.cli(source, "commit", other).data.container;
    fixture.cli(mirror, "untrack", path);
    await rm(local);
    fixture.cli(mirror, "checkout", current.container_id, "--to", path);
  }
  const draft = "edits from the other window";
  await writeFile(local, draft);

  if (batch) {
    await dialog.getByRole("button", { name: "处理冲突", exact: true }).click();
    await dialog.getByRole("heading", { name: "提交冲突", exact: true }).waitFor();
    assert.deepEqual(requests("commit"), []);
  }
  if (handlingOnly) {
    await dialog.getByRole("button", { name: "取消", exact: true }).click();
  } else {
    const response = page.waitForResponse(replies => replies.url().endsWith("/api") &&
      replies.request().postDataJSON().action === "commit");
    const label = pull ? "备份本地后拉取" : "追加到最新版";
    await dialog.getByRole("button", { name: label, exact: true }).click();
    const reply = await response;
    assert.equal(reply.ok(), false, label + " returned HTTP " + reply.status());
    assert.deepEqual(reply.request().postDataJSON().expected_container, { tracked: file.container_id, path: "/" + path });
    const warning = pull ? /已恢复同步/ : /本地追踪对象已更换/;
    await dialog.getByRole("alert").getByText(warning).waitFor();
  }
  const versions = fixture.list("/" + folder);
  assert.equal(versions.find(entry => entry.container_id === file.container_id).latest_version, 2);
  if (current !== file) assert.equal(versions.find(entry => entry.container_id === current.container_id).latest_version, 1);
  const tracked = fixture.cli(mirror, "status").entries.find(entry => entry.path === path);
  assert.deepEqual([tracked.container_id, tracked.state], [current.container_id, "modified"]);
  assert.equal(await readFile(local, "utf8"), draft);
}

test("a stale append confirmation cannot submit to a replacement container", { timeout: 30_000 },
  t => checkStaleCommitTarget(t, "append"));
test("an old batch conflict cannot submit to a replacement container", { timeout: 30_000 },
  t => checkStaleCommitTarget(t, "batch"));
test("opening a resolved batch conflict does not publish the local draft", { timeout: 30_000 },
  t => checkStaleCommitTarget(t, "handling"));
test("a stale backup-and-pull confirmation cannot upload the local draft", { timeout: 30_000 },
  t => checkStaleCommitTarget(t, "pull"));

async function checkAppendDestination(t, moveBeforeAdmission) {
  const uploads = [];
  let beforeUpload;
  const fixture = await startFixture(t, { async observeServer(request) {
    if (request.method !== "POST" || !request.url.endsWith("/versions")) return;
    const params = request.headers["zxs-params"];
    uploads.push(params ? JSON.parse(Buffer.from(params, "base64url").toString("utf8")) : null);
    if (beforeUpload) {
      const move = beforeUpload;
      beforeUpload = undefined;
      await move();
    }
  } });
  const { browser, entrance, folder, mirror, source, data } = fixture;
  const list = async directory => (await fixture.cliAsync(mirror, "ls", "/" + directory)).containers;
  const [file] = await list(folder);
  const local = folder + "/" + file.name;
  const draft = "unpublished local content";
  const shownFolder = "disk0/第一次移动";
  const shown = "/" + shownFolder + "/" + file.name;
  const finalFolder = "disk0/第二次移动";
  const finalName = "新名称.txt";
  const final = "/" + finalFolder + "/" + finalName;
  await rm(join(mirror, folder, ".zxsignore"));
  await fixture.cliAsync(mirror, "checkout", file.container_id);
  await writeFile(join(mirror, local), draft);
  await writeFile(join(source, local), "published v2 before the moves");
  await fixture.cliAsync(source, "commit", local);
  await fixture.cliAsync(source, "patch", file.container_id, "--folder", "/" + shownFolder);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const append = dialog.getByRole("button", { name: "追加到最新版", exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await page.getByRole("row").filter({ has: button(file.name) }).getByRole("button", { name: "提交", exact: true }).click();
  await dialog.getByRole("heading", { name: "提交冲突", exact: true }).waitFor();
  assert.ok((await dialog.textContent()).includes(shown));

  const move = () => fixture.cliAsync(source, "patch", file.container_id, "--folder", "/" + finalFolder, "--name", finalName);
  if (moveBeforeAdmission) beforeUpload = move;
  else await move();
  uploads.length = 0;
  const denied = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "commit" && reply.request().postDataJSON().choice === "append");
  await append.click();
  const response = await denied;
  assert.equal(response.status(), 409);
  assert.deepEqual(response.request().postDataJSON().expected_container, { tracked: file.container_id, path: shown });
  const rejection = await response.json();
  assert.equal(rejection.code, "commit_conflict", rejection.message);
  assert.deepEqual(rejection.expected_container, { tracked: file.container_id, path: final });
  await dialog.getByRole("alert").getByText(/\/disk0\/第二次移动\/新名称\.txt/).waitFor();
  assert.equal((await list(finalFolder))[0].latest_version, 2);
  await assert.rejects(stat(join(data, finalFolder, finalName, "v000003")), { code: "ENOENT" });
  assert.equal(await readFile(join(mirror, local), "utf8"), draft);
  assert.deepEqual(uploads, moveBeforeAdmission ? [{ expected_version: 2, expected_path: shown }] : []);

  await writeFile(join(source, finalFolder, finalName), "published v3 at the confirmed path");
  assert.equal((await fixture.cliAsync(source, "commit", join(finalFolder, finalName))).data.version.version, 3);
  uploads.length = 0;
  await append.click();
  await page.getByText("已提交 v4 到 " + final + "。", { exact: true }).waitFor();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(requests("commit").map(request => request.choice), ["stop", "append", "append"]);
  assert.deepEqual(requests("commit").at(-1).expected_container, { tracked: file.container_id, path: final });
  assert.deepEqual(uploads, [{ expected_version: 3, expected_path: final }]);
  assert.equal(await readFile(join(data, finalFolder, finalName, "v000004", finalName), "utf8"), draft);
  assert.equal((await list(finalFolder))[0].latest_version, 4);
}

test("append asks again after the displayed destination moves, but accepts a newer version there", { timeout: 30_000 },
  t => checkAppendDestination(t, false));
test("a move before the confirmed upload arrives asks again without retrying the upload", { timeout: 30_000 },
  t => checkAppendDestination(t, true));

async function checkFirstCommitConfirmation(t, { choice, change, batch = false }) {
  const serverRequests = [];
  const fixture = await startFixture(t, {
    observeServer(request) {
      const url = new URL(request.url, "http://localhost");
      serverRequests.push(request.method + " " + (url.searchParams.has("ids") ? request.url : url.pathname));
    },
  });
  const { browser, entrance, folder, mirror, source, data } = fixture;
  const list = async () => (await fixture.cliAsync(mirror, "ls", "/" + folder)).containers;
  const [file] = await list();
  const path = folder + "/" + file.name;
  const local = join(mirror, path);
  const draft = "untracked private draft";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(local, draft);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const dialogButton = name => dialog.getByRole("button", { name, exact: true });
  const conflict = dialog.getByRole("heading", { name: "提交冲突", exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  if (batch) {
    await button("提交当前目录").click();
    await dialog.getByRole("heading", { name: "目录提交结果", exact: true }).waitFor();
  } else {
    await page.getByRole("row").filter({ has: button(file.name) })
      .getByRole("button", { name: "提交", exact: true }).click();
    await conflict.waitFor();
  }

  let replacement;
  if (change) await fixture.cliAsync(source, "recycle", "move", file.container_id);
  if (change === "replaced") {
    const other = folder + "/新容器.txt";
    await writeFile(join(source, other), "replacement v1");
    replacement = (await fixture.cliAsync(source, "commit", other, "--name", file.name)).data.container;
  }
  const firstRequest = serverRequests.length;
  if (batch) {
    await dialogButton("处理冲突").click();
    await conflict.waitFor();
    assert.equal(serverRequests.length, firstRequest);
  }

  const newName = "独立草稿.txt";
  if (choice === "new") {
    await dialogButton("另存为新文件").click();
    await dialog.getByRole("textbox", { name: "新文件名" }).fill(newName);
    assert.equal(serverRequests.length, firstRequest);
  }
  const reply = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().choice === choice);
  const labels = { append: "追加到最新版", pull: "备份本地后拉取", new: "另存" };
  await dialogButton(labels[choice]).click();
  const response = await reply;
  assert.deepEqual(response.request().postDataJSON().expected_container, { same_name: file.container_id });
  const requests = serverRequests.slice(firstRequest).filter(request => request.includes(" /containers"));

  if (change && choice !== "new") {
    assert.equal(response.ok(), false);
    await dialog.getByRole("alert").getByText(/同名文件已变化/).waitFor();
    assert.deepEqual(requests, ["GET /containers"]);
    assert.deepEqual((await list()).map(entry => [entry.container_id, entry.latest_version]),
      replacement ? [[replacement.container_id, 1]] : []);
    assert.equal(await readFile(local, "utf8"), draft);
    return;
  }

  assert.equal(response.status(), 200);
  const result = await response.json();
  await dialog.waitFor({ state: "hidden" });
  if (choice === "pull") {
    assert.equal(result.outcome, "pulled");
    assert.equal(await readFile(result.data.backup, "utf8"), draft);
    assert.equal(await readFile(local, "utf8"), "published content");
    assert.equal((await list())[0].latest_version, 1);
    assert.deepEqual(requests, ["GET /containers", "GET /containers?ids=" + file.container_id,
      "GET /containers/" + file.container_id + "/versions/1/payload"]);
  } else if (choice === "append") {
    assert.equal(result.data.container.container_id, file.container_id);
    assert.equal(result.data.version.version, 2);
    assert.equal(await readFile(join(data, path, "v000002", file.name), "utf8"), draft);
    assert.deepEqual(requests, ["GET /containers", "POST /containers/" + file.container_id + "/versions"]);
  } else {
    assert.equal(result.data.container.name, newName);
    assert.equal(result.data.version.version, 1);
    assert.equal(await readFile(join(data, folder, newName, "v000001", newName), "utf8"), draft);
    assert.deepEqual(requests, ["POST /containers"]);

    const cliPath = folder + "/CLI 新文件.txt";
    await writeFile(join(mirror, cliPath), "CLI first edition");
    const cli = await fixture.cliAsync(mirror, "commit", cliPath, "--on-conflict", "pull");
    assert.equal(cli.outcome, "committed");
    assert.equal(cli.data.version.version, 1);
  }
}

test("a first same-name pull cannot publish after the target is removed", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "pull", change: "removed" }));
test("a first same-name append cannot publish to a replacement", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "append", change: "replaced" }));
test("a first same-name batch conflict only opens the choices and guards the original target", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "pull", change: "removed", batch: true }));
test("a confirmed first same-name append uses one lookup and appends directly", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "append" }));
test("a confirmed first same-name pull backs up the local draft", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "pull" }));
test("a first same-name conflict can save as an explicit new name after remote removal", { timeout: 30_000 },
  t => checkFirstCommitConfirmation(t, { choice: "new", change: "removed" }));

test("an old bundle toolbar confirmation cannot submit a replacement at the same path", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, mirror, source } = fixture;
  const member = "成员.txt";
  async function publishBundle(name) {
    const path = "disk0/" + name;
    await mkdir(join(source, path));
    await writeFile(join(source, path, member), name);
    fixture.cli(source, "init-bundle", path);
    return fixture.cli(source, "commit", path).data.container;
  }
  const file = await publishBundle("原目录.zip");
  const replacement = await publishBundle("替换目录.zip");
  const path = "disk0/" + file.name;
  const local = join(mirror, path);
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(join(local, member), "old unpublished edit");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button(file.name).click();
  await button("提交目录包").click();
  await dialog.getByRole("heading", { name: "提交目录包", exact: true }).waitFor();

  fixture.cli(mirror, "untrack", path);
  await rm(local, { recursive: true });
  fixture.cli(mirror, "checkout", replacement.container_id, "--to", path);
  await writeFile(join(local, member), "new unpublished edit");
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON().action === "commit");
  await dialog.getByRole("button", { name: "提交", exact: true }).click();
  const reply = await response;
  assert.equal(reply.ok(), false, "stale bundle confirmation returned HTTP " + reply.status());
  assert.equal(reply.request().postDataJSON().expected_container, file.container_id);
  await dialog.getByRole("alert").getByText(/本地追踪对象已更换/).waitFor();
  assert.deepEqual(fixture.list("/disk0").map(entry => entry.latest_version), [1, 1]);
  assert.equal(await readFile(join(local, member), "utf8"), "new unpublished edit");
});

async function checkDismissedBundleConflict(t, { switchServer = false, alreadyTracked = false } = {}) {
  const fixture = await startFixture(t);
  const second = switchServer ? await startFixture(t) : null;
  const { browser, entrance, source, mirror } = fixture;
  const name = "同名目录.zip";
  const relative = "disk0/" + name;
  const member = "内容.txt";
  for (const [workspace, contents] of [[source, "published bundle"], [mirror, "local bundle draft"]]) {
    const directory = join(workspace, relative);
    await mkdir(directory);
    await writeFile(join(directory, ".zxsignore"), "");
    await writeFile(join(directory, member), contents);
  }
  const { data: { container } } = fixture.cli(source, "commit", relative);
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const append = dialog.getByRole("button", { name: "追加到最新版", exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button(name).click();
  await button("提交目录包").click();
  await dialog.getByRole("button", { name: "提交", exact: true }).click();
  await dialog.getByRole("heading", { name: "提交冲突", exact: true }).waitFor();
  if (alreadyTracked) {
    fixture.cli(mirror, "checkout", container.container_id, "--to", "disk0/其他本地目录.zip");
  } else {
    fixture.cli(source, "patch", container.container_id, "--name", "已移动目录.zip");
  }
  const { response, release } = await holdApiResponse(page,
    request => request.action === "commit" && request.choice === "append",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    const trigger = await append.elementHandle();
    await append.click();
    const { status, body } = await response;
    assert.equal(status, alreadyTracked ? 409 : 400);
    if (alreadyTracked) assert.equal(body.code, "commit_conflict");
    assert.match(body.message, alreadyTracked ? /已在工作区追踪/ : /同名文件已变化/);
    assert.equal(fixture.list("/disk0").find(file => file.container_id === container.container_id).latest_version, 1);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    if (second) {
      fixture.cli(mirror, "login", second.endpoint);
      await button("刷新").click();
      await page.locator("#server").getByText(second.endpoint, { exact: true }).waitFor();
    } else {
      await button("文件").click();
      await button("disk0").waitFor();
    }
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.ok(await dialog.isHidden());
    const notice = page.locator("#notice");
    if (second) assert.ok(await notice.isHidden());
    else await notice.getByText("提交冲突失败：" + body.message, { exact: true }).waitFor();
    assert.equal(await readFile(join(mirror, relative, member), "utf8"), "local bundle draft");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a dismissed same-name bundle confirmation reports a late failure after navigation", { timeout: 30_000 },
  t => checkDismissedBundleConflict(t));
test("a late same-name bundle confirmation does not report against a newly selected server", { timeout: 30_000 },
  t => checkDismissedBundleConflict(t, { switchServer: true }));
test("a dismissed bundle conflict reports the newly tracked destination after navigation", { timeout: 30_000 },
  t => checkDismissedBundleConflict(t, { alreadyTracked: true }));

test("closing a pending bundle submission reports the conflict without reopening a dialog", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, source, mirror } = fixture;
  const name = "目录包.zip";
  const relative = "disk0/" + name;
  const member = "内容.txt";
  const directory = join(source, relative);
  await mkdir(directory);
  await writeFile(join(directory, ".zxsignore"), "");
  await writeFile(join(directory, member), "published v1");
  const { data: { container } } = fixture.cli(source, "commit", relative);
  fixture.cli(mirror, "checkout", container.container_id);
  const local = join(mirror, relative, member);
  await writeFile(local, "local edit");
  await writeFile(join(directory, member), "published v2");
  fixture.cli(source, "commit", relative);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button(name).click();
  await button("提交目录包").click();
  const finish = await watchDialogSubmit(page);
  const { response, release } = await holdApiResponse(page, request => request.action === "commit",
    async reply => ({ status: reply.status(), body: await reply.json() }));
  try {
    await dialog.getByRole("button", { name: "提交", exact: true }).click();
    const { status, body } = await response;
    assert.equal(status, 409);
    assert.equal(body.code, "commit_conflict");
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    release();
    await finish();
    assert.ok(await dialog.isHidden());
    await page.locator("#notice").getByText("提交目录包失败：" + body.message, { exact: true }).waitFor();
    assert.equal(fixture.list("/disk0").find(item => item.container_id === container.container_id).latest_version, 2);
    assert.equal(await readFile(local, "utf8"), "local edit");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkLateCommit(t, batch) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await fixture.updateOriginal("latest server version");
  const local = join(mirror, folder, file.name);
  await writeFile(local, "unsubmitted local edits");
  if (batch) await writeFile(join(mirror, folder, "独立.txt"), "independent new file");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  const submit = batch ? button("提交当前目录") : page.getByRole("row").filter({ has: button(file.name) })
    .getByRole("button", { name: "提交", exact: true });
  const trigger = await submit.elementHandle();
  const operation = batch ? "commit_directory" : "commit";
  const { response, release } = await holdApiResponse(page, request => request.action === operation,
    async result => ({ status: result.status(), body: await result.json() }));
  try {
    await submit.click();
    const { status, body } = await response;
    if (batch) {
      assert.equal(status, 200);
      assert.equal(body.committed, 1);
      assert.ok(body.issues.some(issue => issue.conflict && issue.path === folder + "/" + file.name));
    } else {
      assert.equal(status, 409);
      assert.equal(body.code, "commit_conflict");
    }
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    const draft = join(root, "尚未保存的草稿");
    await path.fill(draft);
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
    assert.equal(await path.inputValue(), draft);
    if (batch) await page.locator("#notice").getByText("已提交 1 项，1 项待处理。", { exact: true }).waitFor();
    assert.equal(await readFile(local, "utf8"), "unsubmitted local edits");
    assert.equal(fixture.list("/" + folder).find(item => item.container_id === file.container_id).latest_version, 2);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a late batch report keeps the new form and shows its summary", { timeout: 30_000 }, t => checkLateCommit(t, true));
test("a late file commit conflict preserves the new form", { timeout: 30_000 }, t => checkLateCommit(t, false));

test("workspace treats a local case-only rename as two distinct paths", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, source, cli, list } = await startFixture(t);
  const recorded = folder + "/notes.txt";
  const actual = folder + "/Notes.txt";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, recorded), "published notes");
  cli(source, "commit", recorded);
  cli(mirror, "checkout", list("/" + folder).find(file => file.name === "notes.txt").container_id);
  await rename(join(mirror, recorded), join(mirror, actual));
  await writeFile(join(mirror, actual), "local edit");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  const row = page.locator(`#rows [data-row-key="${recorded}"]`);
  await row.getByText("本地缺失", { exact: true }).waitFor();
  await row.getByRole("button", { name: "重新检出", exact: true }).waitFor();
  const independent = page.locator(`#rows [data-row-key="${actual}"]`);
  await independent.getByText("新增未追踪", { exact: true }).waitFor();
  await independent.getByRole("button", { name: "提交", exact: true }).click();
  await page.locator("#notice").getByText("已提交 v1。", { exact: true }).waitFor();
  assert.deepEqual(list("/" + folder).map(file => [file.name, file.latest_version]), [
    ["Notes.txt", 1], ["notes.txt", 1], ["原件.txt", 1],
  ]);
  assert.equal(await readFile(join(mirror, actual), "utf8"), "local edit");
});

async function checkLateDeletionRetry(t, openNewForm) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, root } = fixture;
  const [file] = fixture.list("/" + folder);
  fixture.cli(mirror, "checkout", file.container_id);
  await rm(join(mirror, folder, file.name));
  await fixture.updateOriginal("latest server version");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await button("disk0").click();
  await button("资料").click();
  await button("同步删除").click();
  const finish = await watchDialogSubmit(page);
  const deletion = page.waitForResponse(result =>
    result.url().endsWith("/api") && result.request().postDataJSON().action === "sync_delete");
  const { response, release } = await holdApiResponse(page, request => request.action === "summary");
  const formPath = dialog.getByRole("textbox", { name: "工作区目录" });
  const draft = join(root, "尚未保存的草稿");
  try {
    await dialog.getByRole("button", { name: "移入回收站", exact: true }).click();
    const failed = await deletion;
    assert.equal(failed.status(), 409);
    const { message, reason } = await failed.json();
    assert.equal(reason, "version_changed");
    assert.equal(await response, 200);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    if (openNewForm) {
      await button("选择工作区").click();
      await formPath.fill(draft);
    }
    release();
    await finish();
    const notice = page.locator("#notice");
    if (openNewForm) {
      assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
      assert.equal(await formPath.inputValue(), draft);
      assert.ok(await notice.isHidden());
    } else {
      assert.ok(await dialog.isHidden());
      await notice.getByText("同步删除失败：" + message, { exact: true }).waitFor();
    }
    assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
    assert.deepEqual(fixture.cli(mirror, "recycle", "ls").entries, []);
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("a late deletion retry does not replace a newer form", { timeout: 30_000 }, t => checkLateDeletionRetry(t, true));
test("closing a pending deletion reports its conflict without reopening a dialog", { timeout: 30_000 },
  t => checkLateDeletionRetry(t, false));

async function watchDialogSubmit(page) {
  const form = page.locator("#dialog-form");
  await form.evaluate(element => {
    const submit = element.onsubmit;
    element.onsubmit = event => { element.completedSubmit = submit(event); };
  });
  return () => form.evaluate(element => element.completedSubmit);
}

async function holdApiResponse(page, matches, read = result => result.status()) {
  const captured = Promise.withResolvers();
  const gate = Promise.withResolvers();
  await page.route("**/api", async route => {
    if (!matches(route.request().postDataJSON())) return route.continue();
    const response = await route.fetch();
    captured.resolve(await read(response));
    await gate.promise;
    await route.fulfill({ response });
  });
  return { response: captured.promise, release: gate.resolve };
}

const holdCheckoutResponse = page => holdApiResponse(page, ({ action, choice }) => action === "checkout" && choice === "if_clean");

async function checkUnavailableHistoryRestore(t, recycled) {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  await fixture.updateOriginal("published second version");
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, "unpublished working draft");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const history = fileDetails(page, file.name);
  const version = number => history.locator(".version").filter({ has: page.getByText(`v${number}`, { exact: true }) });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const restore = version(1).getByRole("button", { name: "恢复到工作区", exact: true });
  await restore.waitFor();

  if (recycled) {
    fixture.cli(source, "recycle", "move", file.container_id);
  } else {
    await fixture.pruneHistory(file.container_id);
  }

  await restore.click();
  await dialog.getByRole("alert").getByText(recycled ? /远端文件当前不可用/ : /version 1 not found/).waitFor();
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await restore.waitFor({ state: "hidden" });
  assert.deepEqual(requests("checkout").map(request => request.version), [1]);
  assert.equal(await readFile(local, "utf8"), "unpublished working draft");
  if (recycled) {
    await button(file.name).waitFor({ state: "hidden" });
    assert.equal(fixture.cli(source, "recycle", "ls").entries[0].container.container_id, file.container_id);
  } else {
    assert.ok(await version(2).isVisible());
    assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
  }
}

test("the desktop confirms the prune range and keeps a local draft", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  await fixture.updateOriginal("second");
  const [file] = fixture.list("/" + folder);
  await rm(join(mirror, folder, ".zxsignore"));
  fixture.cli(mirror, "checkout", file.container_id);
  const local = join(mirror, folder, file.name);
  await writeFile(local, "keep this local draft");
  const page = await browser.newPage();
  const button = name => page.getByRole("button", { name, exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href);
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await button("裁剪历史").click();
  await page.getByRole("spinbutton", { name: "版本号或保留版数" }).fill("1");
  await page.getByRole("checkbox", { name: "按保留版数计算" }).check();
  await button("下一步").click();
  await page.getByText("永久删除 v1–v1，保留 v2–v2。", { exact: true }).waitFor();
  assert.deepEqual(requests("prune"), []);
  await button("永久删除").click();
  await page.getByText("历史版本已裁剪，本地文件已保留。", { exact: true }).waitFor();
  await fileDetails(page, file.name).getByText("v1", { exact: true }).waitFor({ state: "hidden" });
  assert.deepEqual(requests("prune").map(({ prune }) => prune), [{
    first_retained_version: 2, expected_first_retained_version: 1, expected_latest_version: 2,
  }]);
  assert.equal(await readFile(local, "utf8"), "keep this local draft");
});

async function preparePruneDialog(fixture, page, url = fixture.entrance.href) {
  const path = fixture.folder + "/原件.txt";
  await writeFile(join(fixture.source, path), "second published version");
  await fixture.cliAsync(fixture.source, "commit", path);
  const { containers: [file] } = await fixture.cliAsync(fixture.source, "ls", "/" + fixture.folder);
  const button = name => page.getByRole("button", { name, exact: true });
  page.setDefaultTimeout(5_000);
  await page.goto(url);
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  await button("裁剪历史").click();
  await button("下一步").click();
  return { file, button, dialog: page.getByRole("dialog") };
}

test("a busy prune retries its confirmed range while another view remains usable", { timeout: 30_000 }, async t => {
  const attempts = [];
  const waiting = Promise.withResolvers();
  const release = Promise.withResolvers();
  t.after(release.resolve);
  const fixture = await startFixture(t, { async observeServer(request, response) {
    if (request.method !== "POST" || !request.url.endsWith("/prune")) return;
    let body = "";
    if (attempts.length === 0) {
      for await (const chunk of request) body += chunk;
      attempts.push({ path: request.url, cut: JSON.parse(body) });
      waiting.resolve();
      await release.promise;
      response.writeHead(409, { "content-type": "application/json" });
      response.end(JSON.stringify({ code: "conflict", reason: "container_busy", message: "reader fixture busy" }));
    } else attempts.push({ path: request.url });
  } });
  const page = await fixture.browser.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  const requests = observeApi(page);
  await button("永久删除").click();
  try {
    await waiting.promise;
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#transfers progress").waitFor();
    assert.ok(await button("裁剪历史").isDisabled());
    await button("工作区").click();
    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill("/unsaved-prune-choice");
  } finally {
    release.resolve();
  }
  await page.getByText("历史版本已裁剪，本地文件已保留。", { exact: true }).waitFor();
  assert.deepEqual(attempts.map(attempt => attempt.path), Array(2).fill(`/containers/${file.container_id}/prune`));
  const confirmed = { first_retained_version: 2, expected_latest_version: 2, expected_first_retained_version: 1 };
  assert.deepEqual(attempts[0].cut, confirmed);
  assert.deepEqual(requests("prune").map(request => request.prune), [confirmed, confirmed]);
  assert.equal(await dialog.getByRole("heading").textContent(), "选择工作区");
  assert.equal(await dialog.getByRole("textbox", { name: "工作区目录" }).inputValue(), "/unsaved-prune-choice");
  const { versions } = await fixture.cliAsync(fixture.source, "detail", file.container_id);
  assert.deepEqual(versions.map(item => item.version), [2]);
});

test("an interrupted prune checks the retained range and waits for a new confirmation", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  await fixture.updateOriginal("another published version");
  const page = await fixture.browser.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  const requests = observeApi(page);
  let interrupted = false, offline = true;
  await page.route("**/api", async route => {
    const { action } = route.request().postDataJSON();
    if (action === "prune" && !interrupted) {
      interrupted = true;
      await fixture.pruneHistory(file.container_id, {
        first_retained_version: 2, expected_first_retained_version: 1, expected_latest_version: 3,
      });
      return route.abort("connectionclosed");
    }
    if (action === "detail" && offline) return route.fulfill({ status: 503, json: { message: "服务器尚在启动" } });
    return route.continue();
  });
  await button("永久删除").click();
  await dialog.getByRole("heading", { name: "裁剪结果待核对" }).waitFor();
  assert.deepEqual(requests("detail").map(({ id }) => id), [file.container_id]);
  assert.equal(requests("prune").length, 1);
  await fixture.restart();
  offline = false;
  await button("核对现状").click();
  await dialog.getByText("服务器当前保留 v2–v3。", { exact: true }).waitFor();
  await dialog.getByText("永久删除 v2–v2，保留 v3–v3。", { exact: true }).waitFor();
  assert.equal(requests("prune").length, 1);
  await button("永久删除").click();
  await page.getByText("历史版本已裁剪，本地文件已保留。", { exact: true }).waitFor();
  assert.deepEqual(requests("prune").map(({ prune }) => prune.expected_first_retained_version), [1, 2]);
  const { versions } = await fixture.cliAsync(fixture.source, "detail", file.container_id);
  assert.deepEqual(versions.map(item => item.version), [3]);
});

test("a lost prune response is resolved by checking history without resending the write", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  const requests = observeApi(page);
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action !== "prune") return route.continue();
    assert.equal((await route.fetch()).status(), 200);
    return route.abort("connectionclosed");
  });
  await button("永久删除").click();
  await page.getByText("服务器当前保留 v2–v2。所选范围已裁剪。", { exact: true }).waitFor();
  await fileDetails(page, file.name).getByText("v1", { exact: true }).waitFor({ state: "hidden" });
  await dialog.waitFor({ state: "hidden" });
  assert.equal(requests("prune").length, 1);
  assert.deepEqual(requests("detail").map(({ id }) => id), [file.container_id]);
});

test("a changed workspace stops a busy prune before another attempt", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  const { button, dialog, file } = await preparePruneDialog(fixture, page);
  const workspace = join(fixture.root, "另一个工作区");
  await mkdir(workspace);
  const seen = Promise.withResolvers();
  const release = Promise.withResolvers();
  const requests = observeApi(page);
  await page.route("**/api", async route => {
    if (route.request().postDataJSON().action !== "prune") return route.continue();
    seen.resolve();
    await release.promise;
    return route.fulfill({ status: 409, json: { code: "conflict", reason: "container_busy", message: "fixture busy" } });
  });
  try {
    const finished = await watchDialogSubmit(page);
    await button("永久删除").click();
    await seen.promise;
    await dialog.waitFor({ state: "hidden" });
    await button("工作区").click();
    await button("选择工作区").click();
    await dialog.getByRole("textbox", { name: "工作区目录" }).fill(workspace);
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await button("另一个工作区").waitFor();
    await dialog.waitFor({ state: "hidden" });
    release.resolve();
    await finished();
    assert.equal(requests("prune").length, 1);
    assert.ok(await dialog.isHidden());
    assert.equal(await page.getByText("历史版本已裁剪，本地文件已保留。", { exact: true }).count(), 0);
    const { versions } = await fixture.cliAsync(fixture.source, "detail", file.container_id);
    assert.deepEqual(versions.map(item => item.version), [1, 2]);
  } finally {
    release.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("prune history distinguishes a switched workspace from a changed remote history", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const context = await fixture.browser.newContext();
  const page = await context.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  const other = join(fixture.root, "第二个工作区");
  await mkdir(other);

  const second = await context.newPage();
  const control = name => second.getByRole("button", { name, exact: true });
  await second.goto(fixture.entrance.origin);
  await control("工作区").click();
  await control("选择工作区").click();
  await second.getByRole("textbox", { name: "工作区目录" }).fill(other);
  await control("保存").click();
  await control("第二个工作区").waitFor();
  await button("永久删除").click();
  await dialog.getByRole("alert").getByText(/工作区或服务器已切换/).waitFor();
  assert.equal(fixture.list("/" + fixture.folder)[0].container_id, file.container_id);
  assert.equal(fixture.list("/" + fixture.folder)[0].latest_version, 2);

  const current = await preparePruneDialog(fixture, second, fixture.entrance.origin);
  const genericConflict = route => route.request().postDataJSON().action === "prune"
    ? route.fulfill({ status: 409, json: { code: "remote_conflict", message: "fixture policy conflict" } })
    : route.continue();
  await second.route("**/api", genericConflict);
  await current.button("永久删除").click();
  await current.dialog.getByRole("alert").getByText("fixture policy conflict", { exact: true }).waitFor();
  await second.unroute("**/api", genericConflict);
  await current.dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await current.button("裁剪历史").click();
  await current.button("下一步").click();
  await fixture.updateOriginal("another client published a version");
  await current.button("永久删除").click();
  await current.dialog.getByRole("alert").getByText(/服务器上的历史已变化/).waitFor();
});

test("prune history refreshes the file list if the remote container is gone", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  fixture.cli(fixture.source, "recycle", "move", file.container_id);
  await button("永久删除").click();
  await dialog.getByRole("alert").waitFor();
  await button(file.name).waitFor({ state: "hidden" });
  assert.ok(await page.locator("#details").isHidden());
});

test("a late prune history refresh cannot put a list error in the next form", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const page = await fixture.browser.newPage();
  const { file, button, dialog } = await preparePruneDialog(fixture, page);
  const { response, release } = await holdApiResponse(page, ({ action }) => action === "prune");
  await page.route("**/api", route => route.request().postDataJSON().action === "list"
    ? route.fulfill({ status: 500, json: { code: "internal", message: "列表暂不可用" } })
    : route.fallback());
  const refresh = page.waitForResponse(response => response.url().endsWith("/api") &&
    response.request().postDataJSON().action === "list");
  try {
    const completed = await watchDialogSubmit(page);
    await button("永久删除").click();
    assert.equal(await response, 200);
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#edit-tags").click();
    const tags = dialog.locator("input[name=tags]");
    await tags.fill("尚未保存");
    fixture.cli(fixture.source, "recycle", "move", file.container_id);
    release();
    assert.equal((await refresh).status(), 500);
    await completed();
    assert.equal(await dialog.getByRole("heading").textContent(), "编辑标签");
    assert.equal(await tags.inputValue(), "尚未保存");
    assert.ok(await dialog.getByRole("alert").isHidden());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a history restore removes a stale file when another client recycled it", { timeout: 30_000 },
  t => checkUnavailableHistoryRestore(t, true));
test("a history restore drops a pruned version but keeps the current history", { timeout: 30_000 },
  t => checkUnavailableHistoryRestore(t, false));

test("an acknowledged history checkout refreshes the old listing after a remote move", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  await fixture.updateOriginal("published second version");
  const [file] = fixture.list("/" + folder);
  await rm(join(mirror, folder, ".zxsignore"));
  const movedFolder = "disk0/新位置";
  const movedName = "已移动.txt";
  const local = movedFolder + "/" + movedName;
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(file.name).click();
  const history = fileDetails(page, file.name);
  const restore = history.locator(".version").filter({ has: page.getByText("v1", { exact: true }) })
    .getByRole("button", { name: "恢复到工作区", exact: true });
  await restore.waitFor();
  fixture.cli(source, "patch", file.container_id, "--folder", "/" + movedFolder, "--name", movedName);

  const { response, release } = await holdApiResponse(page, request => request.action === "detail");
  try {
    await restore.click();
    const receipt = page.locator("#notice").getByText("已恢复 v1 到工作区 · " + local + "，待提交", { exact: true });
    await receipt.waitFor();
    assert.equal(await readFile(join(mirror, local), "utf8"), "published content");
    assert.equal(fixture.list("/" + movedFolder)[0].latest_version, 2);
    assert.ok(await row(file.name).isVisible());
    release();
    await row(file.name).waitFor({ state: "hidden" });
    await history.waitFor({ state: "hidden" });
    assert.equal(await response, 200);
    assert.ok(await receipt.isVisible());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function openMovedHistoryForPagination(t) {
  let folderFilter;
  const fixture = await startFixture(t, { observeServer(request) {
    const url = new URL(request.url, "http://localhost");
    if (request.method === "GET" && url.pathname === "/containers" && url.searchParams.get("folder") === folderFilter) {
      url.searchParams.set("limit", "1");
      request.url = url.pathname + url.search;
    }
  } });
  const { browser, entrance, folder, mirror, source } = fixture;
  folderFilter = "/" + folder;
  await rm(join(mirror, folder, ".zxsignore"));
  const original = `${folder}/原件.txt`;
  await writeFile(join(source, original), "published second version");
  const { data: { container: file } } = await fixture.cliAsync(source, "commit", original);
  const [first, earlier, selected, later] = ["a.txt", "b.txt", "c.txt", "d.txt"];
  await fixture.cliAsync(source, "patch", file.container_id, "--name", first);
  for (const name of [earlier, selected, later]) {
    await writeFile(join(source, folder, name), name);
    await fixture.cliAsync(source, "commit", `${folder}/${name}`);
  }

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const more = button("加载下一页");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await more.click();
  await row(earlier).waitFor();
  await more.click();
  await row(selected).waitFor();
  await row(first).click();
  const history = fileDetails(page, first);
  const restore = history.locator(".version")
    .filter({ has: page.getByText("v1", { exact: true }) }).getByRole("button", { name: "恢复到工作区", exact: true });
  await restore.waitFor();

  const moved = "disk0/新位置";
  await fixture.cliAsync(source, "patch", file.container_id, "--folder", "/" + moved);
  const receipt = page.locator("#notice").getByText(`已恢复 v1 到工作区 · ${moved}/${first}，待提交`, { exact: true });
  return { page, row, button, more, restore, receipt, history, mirror, moved, first, earlier, selected, later, folderFilter };
}

test("a history checkout's fallback refresh keeps a newer later-page selection", { timeout: 30_000 }, async t => {
  const { page, row, button, more, restore, receipt, mirror, moved, first, earlier, selected, later, folderFilter } =
    await openMovedHistoryForPagination(t);
  const { response, release } = await holdApiResponse(page,
    ({ action, filter }) => action === "list" && filter.folder === folderFilter && filter.cursor === null,
    reply => reply.json());
  try {
    await restore.click();
    assert.deepEqual((await response).containers.map(container => container.name), [earlier]);
    await receipt.waitFor();
    await row(selected).click();
    const history = fileDetails(page, selected);
    await history.getByText("v1", { exact: true }).waitFor();
    await button("添加标签").click();
    const dialog = page.getByRole("dialog");
    const tags = dialog.getByRole("textbox", { name: "标签，用逗号分隔", exact: true });
    await tags.fill("我的新标签");
    release();
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.equal(await tags.inputValue(), "我的新标签");
    assert.ok(await history.isVisible());
    assert.ok(await receipt.isVisible());
    assert.equal(await readFile(join(mirror, moved, first), "utf8"), "published content");

    await dialog.getByRole("button", { name: "取消", exact: true }).click();
    await more.click();
    await row(later).waitFor();
    assert.equal(await row(selected).getAttribute("aria-current"), "true");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a history checkout's fallback refresh does not replace a pending next page", { timeout: 30_000 }, async t => {
  const { page, row, more, restore, receipt, history, moved, later, folderFilter } = await openMovedHistoryForPagination(t);
  const requests = observeApi(page);
  const detail = await holdApiResponse(page, request => request.action === "detail", reply => reply.json());
  let nextPage;
  try {
    await restore.click();
    assert.equal((await detail.response).container.folder, "/" + moved);
    await receipt.waitFor();
    nextPage = await holdApiResponse(page,
      ({ action, filter }) => action === "list" && filter.folder === folderFilter && filter.cursor !== null,
      reply => reply.json());
    await more.click();
    assert.deepEqual((await nextPage.response).containers.map(container => container.name), [later]);
    detail.release();
    await history.waitFor({ state: "hidden" });
    nextPage.release();
    await page.waitForFunction(() => !document.getElementById("table").hasAttribute("aria-busy"));
    assert.equal(requests("list").length, 1);
    await row(later).waitFor();
    assert.ok(await receipt.isVisible());
  } finally {
    detail.release();
    nextPage?.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late restoration conflict preserves another file's tag dialog", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source } = fixture;
  const [original] = fixture.list("/" + folder);
  const name = "第二个文件.txt";
  const local = join(mirror, folder, original.name);
  await writeFile(join(source, folder, name), "another file");
  fixture.cli(source, "commit", folder + "/" + name);
  fixture.cli(mirror, "checkout", original.container_id);
  await writeFile(local, "unsaved local changes");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(original.name).click();
  const restore = button("恢复到工作区");
  const trigger = await restore.elementHandle();
  const { response, release } = await holdCheckoutResponse(page);
  try {
    await restore.click();
    assert.equal(await response, 409);
    await button(name).click();
    await fileDetails(page, name).waitFor();
    await page.locator("#edit-tags").click();
    const tags = dialog.locator("input[name=tags]");
    await tags.fill("尚未保存");
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.equal(await dialog.getByRole("heading").textContent(), "编辑标签");
    assert.equal(await tags.inputValue(), "尚未保存");
    assert.equal(await readFile(local, "utf8"), "unsaved local changes");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a newer historical restore owns the backup prompt for the same file", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  await rm(join(mirror, folder, ".zxsignore"));
  await fixture.updateOriginal("published second version");
  await fixture.updateOriginal("published third version");
  fixture.cli(mirror, "checkout", file.container_id);
  await writeFile(local, "unpublished working draft");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const restore = version => page.locator(".history-list .version")
    .filter({ has: page.getByText("v" + version, { exact: true }) })
    .getByRole("button", { name: "恢复到工作区", exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const older = await restore(1).elementHandle();
  const { response, release } = await holdApiResponse(page, ({ action, choice, version }) =>
    action === "checkout" && choice === "if_clean" && version === 1);
  try {
    await restore(1).click();
    assert.equal(await response, 409);
    await restore(2).click();
    const backup = dialog.getByRole("button", { name: "备份后恢复", exact: true });
    await backup.waitFor();
    const prompt = await dialog.locator("#dialog-body").textContent();
    await backup.click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await readFile(local, "utf8"), "published second version");

    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), older);
    assert.ok(await dialog.isHidden(), "the older request reopened a backup prompt");
    assert.equal(prompt, "备份当前修改后恢复 v2。");
    assert.equal(await readFile(local, "utf8"), "published second version");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a newer historical restore owns the sidebar notice for the same file", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  await fixture.updateOriginal("published second version");
  const [file] = fixture.list("/" + folder);
  const path = `${folder}/${file.name}`;
  const local = join(mirror, path);
  await rm(join(mirror, folder, ".zxsignore"));

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const restore = number => fileDetails(page, file.name).locator(".version")
    .filter({ has: page.getByText(`v${number}`, { exact: true }) })
    .getByRole("button", { name: "恢复到工作区", exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const trigger = await restore(2).elementHandle();
  const { response, release } = await holdApiResponse(page,
    request => request.action === "checkout" && request.version === 2);
  try {
    await restore(2).click();
    assert.equal(await response, 200);
    assert.equal(await readFile(local, "utf8"), "published second version");
    await restore(1).click();
    const notice = page.locator("#notice");
    await notice.getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.match(await notice.textContent(), /已恢复 v1 到工作区.*待提交/);
    assert.deepEqual(requests("checkout").map(request => request.version), [2, 1]);
    assert.equal(await readFile(local, "utf8"), "published content");
    const tracked = fixture.cli(mirror, "status").entries.find(entry => entry.path === path);
    assert.equal(tracked.restored_from, 1);
    assert.ok(await page.getByRole("dialog").isHidden());
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a completed checkout keeps the active workspace directory read", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const name = "原件.txt";
  const directory = "新打开的目录";
  const draft = "本地草稿.txt";
  await mkdir(join(mirror, directory));
  await writeFile(join(mirror, directory, draft), "local working draft");
  await rm(join(mirror, folder, ".zxsignore"));
  await fixture.updateOriginal("newer published version");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = label => page.getByRole("button", { name: label, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(name).click();
  const checkout = await holdApiResponse(page, request =>
    request.action === "checkout" && request.version === 1);
  const opened = Promise.withResolvers();
  const releaseRead = Promise.withResolvers();
  let reads = 0;
  await page.route("**/api", async route => {
    const { action, directory: path } = route.request().postDataJSON();
    if (action !== "browse_workspace" || path !== directory) return route.fallback();
    if (++reads !== 1) {
      return route.fulfill({ status: 503, json: { message: "工作区暂时不可读" } });
    }
    const first = await route.fetch();
    opened.resolve(first.status());
    await releaseRead.promise;
    return route.fulfill({ response: first });
  });
  try {
    await fileDetails(page, name).locator(".version").last()
      .getByRole("button", { name: "恢复到工作区" }).click();
    assert.equal(await checkout.response, 200);
    await button("工作区").click();
    await page.locator("#rows").getByRole("button", { name: directory, exact: true }).click();
    assert.equal(await opened.promise, 200);

    checkout.release();
    await page.locator("#notice").getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
    releaseRead.resolve();
    await page.locator("#rows").getByRole("button", { name: draft, exact: true }).waitFor();
    await page.locator("#table:not([aria-busy])").waitFor();
    assert.equal(await page.locator("#crumbs [aria-current=location]").textContent(), directory);
    assert.equal(reads, 2);
    assert.equal(await readFile(join(mirror, directory, draft), "utf8"), "local working draft");
    assert.equal(await readFile(join(mirror, folder, name), "utf8"), "published content");
    assert.equal(fixture.cli(mirror, "status").entries
      .find(entry => entry.path === `${folder}/${name}`).restored_from, 1);
  } finally {
    checkout.release();
    releaseRead.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("checkout rereads a directory after its older snapshot finishes", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const path = `${folder}/${file.name}`;
  await rm(join(mirror, folder, ".zxsignore"));
  await fixture.updateOriginal("newer published version");
  fixture.cli(mirror, "checkout", file.container_id);
  await rm(join(mirror, path));
  await writeFile(join(mirror, folder, "旁边的草稿.txt"), "separate local draft");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const requested = Promise.withResolvers();
  const allowCheckout = Promise.withResolvers();
  const captured = Promise.withResolvers();
  const allowBrowse = Promise.withResolvers();
  let reads = 0;
  await page.route("**/api", async route => {
    const { action, version, directory } = route.request().postDataJSON();
    if (action === "checkout" && version === 1) {
      requested.resolve();
      await allowCheckout.promise;
    } else if (action === "browse_workspace" && directory === folder && ++reads === 1) {
      const response = await route.fetch();
      const { entries } = await response.json();
      captured.resolve(entries.find(entry => entry.path === path).state);
      await allowBrowse.promise;
      return route.fulfill({ response });
    }
    return route.continue();
  });
  try {
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await button("disk0").click();
    await button("资料").click();
    await button(file.name).click();
    await fileDetails(page, file.name).locator(".version").last()
      .getByRole("button", { name: "恢复到工作区" }).click();
    await requested.promise;
    await button("工作区").click();
    await button("disk0").click();
    await button("资料").click();
    assert.equal(await captured.promise, "missing");

    allowCheckout.resolve();
    await page.locator("#notice").getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
    assert.equal(reads, 1);
    allowBrowse.resolve();
    const row = page.getByRole("row").filter({ has: button(file.name) });
    await row.getByText("有本地修改", { exact: true }).waitFor();
    await row.getByText("v1", { exact: true }).waitFor();
    assert.equal(reads, 2);
    assert.equal(await readFile(join(mirror, path), "utf8"), "published content");
    assert.equal(await readFile(join(mirror, folder, "旁边的草稿.txt"), "utf8"), "separate local draft");
  } finally {
    allowCheckout.resolve();
    allowBrowse.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a late successful restoration does not refresh the new workspace", { timeout: 30_000 }, async t => {
  const { browser, entrance, folder, mirror, root } = await startFixture(t);
  const other = join(root, "第二个工作区");
  const name = "原件.txt";
  const otherFile = join(other, folder, name);
  await mkdir(join(other, folder), { recursive: true });
  await writeFile(otherFile, "independent content");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(name).click();
  const restore = button("恢复到工作区");
  const trigger = await restore.elementHandle();
  const { response, release } = await holdCheckoutResponse(page);
  try {
    await restore.click();
    assert.equal(await response, 200);
    assert.equal(await readFile(join(mirror, folder, name), "utf8"), "published content");
    const transfers = page.locator("#transfers > .transfer");
    await transfers.waitFor();
    await button("工作区").click();
    await button("选择工作区").click();
    await page.getByRole("textbox", { name: "工作区目录" }).fill(other);
    await button("保存").click();
    await button("第二个工作区").waitFor();
    await page.locator("#rows").getByRole("button", { name: "disk0", exact: true }).waitFor();
    assert.equal(await transfers.count(), 0);
    const listings = requests("browse_workspace").length;
    release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.equal(requests("browse_workspace").length, listings);
    assert.ok(await page.locator("#notice").isHidden());
    assert.equal(await readFile(otherFile, "utf8"), "independent content");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a different history version identifies the interrupted checkout without offering to overwrite it", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, root } = fixture;
  const name = "恢复历史.zip";
  const path = folder + "/" + name;
  const member = "指南.txt";
  const ordinary = Buffer.from("UEsFBgAAAAAAAAAAAAAAAAAAAAAAAA==", "base64");
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, path), ordinary);
  const { data: { container } } = fixture.cli(source, "commit", path);
  const id = container.container_id;
  const writer = join(root, "latest-bundle-writer");
  await mkdir(join(writer, path), { recursive: true });
  await writeFile(join(writer, path, ".zxsignore"), "# ordinary manifest\n");
  await writeFile(join(writer, path, member), "latest directory bundle");
  const { data: { version } } = fixture.cli(writer, "commit", path, "--on-conflict", "append");
  assert.equal(version.version, 2);
  const checked = fixture.cli(mirror, "checkout", id);
  assert.equal(checked.bundle, true);
  const local = join(mirror, path);
  const parent = join(mirror, folder);
  await writeFile(join(local, member), "unsubmitted guide");
  const mode = (await stat(parent)).mode & 0o777;
  try {
    await chmod(parent, 0o555);
    if (await access(parent, constants.W_OK).then(() => true, error => {
      if (error.code !== "EACCES") throw error;
      return false;
    })) return t.skip("requires an enforced read-only directory");
    await assert.rejects(fixture.cliAsync(mirror, "checkout", id, "--version", "1", "--backup"), { code: 3 });
  } finally {
    await chmod(parent, mode);
  }
  const interrupted = fixture.cli(mirror, "status").entries.find(row => row.container_id === id);
  assert.deepEqual([interrupted.state, interrupted.version], ["interrupted", 1]);
  assert.equal(await readFile(join(interrupted.backup, member), "utf8"), "unsubmitted guide");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const nextCheckout = choice => page.waitForResponse(reply => {
    if (!reply.url().endsWith("/api")) return false;
    const request = reply.request().postDataJSON();
    return request.action === "checkout" && request.choice === choice;
  });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").click();
  await row("资料").click();
  await row(name).click();
  const v2 = page.locator(".history-list .version").filter({ has: page.getByText("v2", { exact: true }) });
  await v2.getByText("now", { exact: true }).waitFor();
  const attempt = nextCheckout("if_clean");
  await v2.getByRole("button", { name: "恢复到工作区", exact: true }).click();
  const rejected = await attempt;
  assert.equal(rejected.status(), 409);
  const guidance = "上次检出中断于 v1。请先在「工作区」重新检出该版本，再切换版本。";
  assert.equal((await rejected.json()).message, guidance);
  await dialog.getByRole("alert").getByText(guidance, { exact: true }).waitFor();
  assert.ok(await dialog.getByRole("button", { name: "备份后恢复", exact: true }).isHidden());
  await dialog.getByRole("button", { name: "关闭", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });

  const trigger = await v2.getByRole("button", { name: "恢复到工作区", exact: true }).elementHandle();
  const delayed = await holdApiResponse(page, request => request.action === "checkout" && request.version === 2);
  try {
    await v2.getByRole("button", { name: "恢复到工作区", exact: true }).click();
    assert.equal(await delayed.response, 409);
    assert.equal(await trigger.getAttribute("aria-busy"), "true");
    await button("工作区").click();
    await row("disk0").click();
    await row("资料").click();
    const interruptedRow = page.getByRole("row").filter({ has: button(name) });
    await interruptedRow.getByText("上次检出中断", { exact: true }).waitFor();
    await interruptedRow.getByText("v1", { exact: true }).waitFor();
    const confirm = nextCheckout("if_clean");
    await interruptedRow.getByRole("button", { name: "重新检出", exact: true }).click();
    assert.equal((await (await confirm).json()).code, "checkout_interrupted");
    await dialog.getByText("备份当前修改后恢复 v1。", { exact: true }).waitFor();
    const resume = nextCheckout("backup");
    await dialog.getByRole("button", { name: "备份后恢复", exact: true }).click();
    const recovered = await resume;
    assert.equal(recovered.status(), 200);
    assert.equal((await recovered.json()).version, 1);
    await page.getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
    assert.deepEqual(await readFile(local), ordinary);
    assert.equal(await readFile(join(interrupted.backup, member), "utf8"), "unsubmitted guide");
    assert.equal(fixture.list("/" + folder).find(c => c.container_id === id).latest_version, 2);
    await dialog.waitFor({ state: "hidden" });
    delayed.release();
    await page.waitForFunction(node => !node.hasAttribute("aria-busy"), trigger);
    assert.ok(await dialog.isHidden(), "the older v2 error must not interrupt the completed v1 recovery");
  } finally {
    delayed.release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

async function checkInterruptedFileWithoutLocalBytes(t, recycle) {
  let interrupt;
  const fixture = await startFixture(t, { async observeServer(request) {
    if (interrupt && request.url.endsWith("/versions/1/payload")) {
      const parent = interrupt;
      interrupt = null;
      await rmdir(parent);
      await writeFile(parent, "a temporary local obstruction");
    }
  } });
  const { browser, entrance, folder, mirror, source } = fixture;
  const [file] = (await fixture.cliAsync(source, "ls", "/" + folder)).containers;
  const id = file.container_id;
  const previous = folder + "/" + file.name;
  const destination = "disk0/恢复";
  const path = destination + "/" + file.name;
  const parent = join(mirror, destination);
  const local = join(mirror, path);
  const current = "published second version";
  await rm(join(mirror, folder, ".zxsignore"));
  await writeFile(join(source, previous), current);
  await fixture.cliAsync(source, "commit", previous);
  await fixture.cliAsync(mirror, "checkout", id);
  await fixture.cliAsync(source, "patch", id, "--folder", "/" + destination);
  await mkdir(parent, { recursive: true });
  interrupt = parent;
  await assert.rejects(fixture.cliAsync(mirror, "checkout", id, "--version", "1"), { code: 1 });
  assert.equal(await readFile(parent, "utf8"), "a temporary local obstruction");
  await rm(parent);
  await mkdir(parent);
  const saved = fixture.cli(mirror, "status").entries.find(entry => entry.container_id === id);
  assert.deepEqual([saved.state, saved.path, saved.version], ["interrupted", path, 1]);
  assert.equal(await readFile(saved.backup, "utf8"), current);
  await assert.rejects(stat(local), { code: "ENOENT" });
  if (recycle) {
    await fixture.cliAsync(source, "recycle", "move", id);
    await fixture.cliAsync(mirror, "sync");
  }

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const requests = observeApi(page);
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row("恢复").click();
  const name = row(file.name);
  const retry = button("重新检出");
  if (recycle) {
    await page.getByText("远端当前不可用", { exact: true }).waitFor();
    assert.equal(await retry.count(), 0);
    await button("解除追踪").click();
    await dialog.getByRole("button", { name: "解除追踪", exact: true }).click();
    await page.locator("#notice").getByText("已解除追踪。", { exact: true }).waitFor();
    await name.waitFor({ state: "detached" });
    assert.deepEqual(requests("untrack"), [{ action: "untrack", path, id }]);
    assert.equal(await readFile(saved.backup, "utf8"), current);
    await assert.rejects(stat(local), { code: "ENOENT" });
    return;
  }
  await page.getByText("上次检出中断", { exact: true }).waitFor();
  const held = await holdApiResponse(page, ({ action }) => action === "checkout" || action === "open",
    reply => reply.json());
  try {
    await name.click();
    const response = await held.response;
    const first = { action: "checkout", id, version: 1, to: path, choice: "if_clean" };
    assert.deepEqual(requests("checkout"), [first]);
    assert.deepEqual(requests("open"), []);
    assert.equal(response.code, "checkout_interrupted");
    assert.ok(await name.isDisabled() && await retry.isDisabled());
    held.release();
    await dialog.getByText("备份当前修改后恢复 v1。", { exact: true }).waitFor();
    await dialog.getByRole("button", { name: "备份后恢复", exact: true }).click();
    await page.locator("#notice").getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
    assert.deepEqual(requests("checkout"), [first, { ...first, choice: "backup" }]);
    assert.equal(await readFile(local, "utf8"), "published content");
    assert.equal(await readFile(saved.backup, "utf8"), current);
    const { containers } = await fixture.cliAsync(source, "ls", "/" + destination);
    assert.equal(containers.find(container => container.container_id === id).latest_version, 2);
  } finally {
    held.release();
    await page.unrouteAll({ behavior: "wait" });
  }
}

test("clicking an interrupted file without local bytes resumes the recorded revision", { timeout: 30_000 },
  t => checkInterruptedFileWithoutLocalBytes(t, false));
test("untracking a recycled interrupted file releases its local path and keeps its backup", { timeout: 30_000 },
  t => checkInterruptedFileWithoutLocalBytes(t, true));

test("restoring the same historical file again only asks for backup after a local edit", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const [file] = fixture.list("/" + folder);
  const local = join(mirror, folder, file.name);
  await fixture.updateOriginal("latest file content");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(file.name).click();
  const restore = page.locator(".history-list .version").last()
    .getByRole("button", { name: "恢复到工作区", exact: true });
  await restore.click();
  await page.getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
  assert.equal(await readFile(local, "utf8"), "published content");

  const repeated = page.waitForResponse(result => result.url().endsWith("/api") &&
    result.request().postDataJSON().action === "checkout");
  await restore.click();
  const response = await repeated;
  assert.equal(response.status(), 200);
  const result = await response.json();
  assert.equal(result.backup, null);
  assert.equal(result.restored_from, 1);
  assert.ok(await dialog.isHidden());

  const edits = "unsubmitted changes with a different file length";
  await writeFile(local, edits);
  await restore.click();
  await dialog.getByRole("heading", { name: "本地文件有修改", exact: true }).waitFor();
  assert.equal(await readFile(local, "utf8"), edits);
  await dialog.getByRole("button", { name: "备份后恢复", exact: true }).click();
  const notice = await page.getByText(/已恢复 v1 到工作区.*备份位于/).textContent();
  assert.equal(await readFile(notice.split("，备份位于 ")[1], "utf8"), edits);
  assert.equal(await readFile(local, "utf8"), "published content");
  assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
});

test("a historical directory bundle rejects a non-ZIP default path and preserves the local file", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, root } = fixture;
  const bundle = `${folder}/历史项目.zip`;
  const name = "旧项目.txt";
  const latest = `${folder}/${name}`;
  const writer = join(root, "writer");
  await mkdir(join(source, bundle));
  await writeFile(join(source, bundle, "成员.txt"), "original bundle content");
  fixture.cli(source, "init-bundle", bundle);
  const { data: { container } } = fixture.cli(source, "commit", bundle);
  fixture.cli(mirror, "patch", container.container_id, "--name", name);
  await mkdir(join(writer, folder), { recursive: true });
  await writeFile(join(writer, latest), "latest plain file content");
  const { data: { version } } = fixture.cli(writer, "commit", latest, "--on-conflict", "append");
  assert.equal(version.version, 2);
  fixture.cli(mirror, "checkout", container.container_id);
  const local = join(mirror, latest);
  assert.equal(await readFile(local, "utf8"), "latest plain file content");

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await button(name).click();
  const restore = page.locator(".history-list .version").last()
    .getByRole("button", { name: "恢复到工作区", exact: true });
  const historical = page.waitForResponse(result => result.url().endsWith("/api") &&
    result.request().postDataJSON().action === "checkout");
  await restore.click();
  assert.equal((await historical).status(), 409);
  await page.getByRole("dialog").getByRole("alert").getByText(/目录包名称须以 \.zip 结尾/).waitFor();
  assert.equal(await readFile(local, "utf8"), "latest plain file content");
  assert.equal(await readFile(join(source, bundle, "成员.txt"), "utf8"), "original bundle content");
  assert.equal(fixture.list("/" + folder).find(item => item.container_id === container.container_id).latest_version, 2);
});

test("renaming an archive with a historical bundle draft requires the exact ZIP name", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, source, root } = fixture;
  const name = "history.zip";
  const path = folder + "/" + name;
  const member = "member.txt";
  const draft = "unsubmitted restore edits";
  const ordinary = Buffer.from("UEsFBgAAAAAAAAAAAAAAAAAAAAAAAA==", "base64");
  const writer = join(root, "other-writer");
  await rm(join(mirror, folder, ".zxsignore"));
  await mkdir(join(source, path));
  await writeFile(join(source, path, member), "editable history");
  fixture.cli(source, "init-bundle", path);
  const { container } = fixture.cli(source, "commit", path).data;
  const id = container.container_id;
  assert.equal(fixture.cli(mirror, "checkout", id).bundle, true);
  await mkdir(join(writer, folder), { recursive: true });
  await writeFile(join(writer, path), ordinary);
  assert.equal(fixture.cli(writer, "commit", path, "--on-conflict", "append").data.version.version, 2);
  assert.equal(fixture.cli(mirror, "checkout", id, "--version", "1").restored_from, 1);
  const local = join(mirror, path, member);
  await writeFile(local, draft);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = page.locator("#rows tr").filter({ has: button(name) });
  const dialog = page.getByRole("dialog");
  const requested = "explicit.attachment";
  const saved = requested + ".ZIP";
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("disk0").click();
  await button("资料").click();
  await row.locator("[data-kind=archive]").waitFor();
  await row.getByRole("button", { name: "移动或重命名文件", exact: true }).click();
  const nameField = dialog.getByRole("textbox", { name: "名称" });
  await nameField.fill(requested);
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  await dialog.getByRole("alert").getByText(/目录包名称须以 \.zip 结尾/).waitFor();
  assert.equal(await nameField.inputValue(), requested);
  assert.equal(fixture.list("/" + folder).find(item => item.container_id === id).name, name);
  const response = page.waitForResponse(reply => reply.url().endsWith("/api") &&
    reply.request().postDataJSON()?.action === "patch");
  await nameField.fill(saved);
  await dialog.getByRole("button", { name: "保存", exact: true }).click();
  const savedReply = await response;
  assert.equal(savedReply.request().postDataJSON().patch.name, saved);
  assert.equal((await savedReply.json()).container.name, saved);
  await dialog.getByRole("heading", { name: "服务器已保存，本地镜像有待处理项", exact: true }).waitFor();
  assert.equal(fixture.list("/" + folder).find(item => item.container_id === id).name, saved);
  assert.equal(await readFile(local, "utf8"), draft);

  const current = fixture.cli(mirror, "checkout", id, "--backup");
  assert.deepEqual([current.local, current.version, current.bundle], [folder + "/" + saved, 2, false]);
  assert.deepEqual(await readFile(join(mirror, current.local)), ordinary);
  assert.equal(await readFile(join(current.backup, member), "utf8"), draft);
});

test("a historical version is restored locally before explicit submission", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror } = fixture;
  const file = join(mirror, folder, "原件.txt");
  await fixture.updateOriginal("latest content");
  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const action = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await row("disk0").waitFor();
  await assert.rejects(stat(file), { code: "ENOENT" });
  await row("disk0").click();
  await row("资料").click();
  await row("原件.txt").click();
  const history = page.locator(".history-list .version").last().getByRole("button");
  await history.waitFor();
  assert.equal(await history.getAttribute("aria-label"), "恢复到工作区");
  await history.click();
  await page.getByText(/已恢复 v1 到工作区.*待提交/).waitFor();
  assert.equal(await readFile(file, "utf8"), "published content");
  assert.equal(fixture.list("/" + folder)[0].latest_version, 2);
  await action("关闭详情").click();
  await action("工作区").click();
  await action("同步已追踪").click();
  await row("disk0").click();
  await row("资料").click();
  await page.getByText("有本地修改", { exact: true }).waitFor();
  assert.equal(await readFile(file, "utf8"), "published content");
  await page.locator("#rows").getByRole("button", { name: "提交", exact: true }).click();
  await page.getByText("已提交 v3。", { exact: true }).waitFor();
  assert.equal(fixture.list("/" + folder)[0].latest_version, 3);
});

test("an acknowledged move between folders preserves the draft and restores history at the new path", { timeout: 30_000 }, async t => {
  const fixture = await startFixture(t, { secondFolder: true });
  const { browser, entrance, folder, mirror, data } = fixture;
  await fixture.updateOriginal("latest content");
  const [entry] = fixture.list("/" + folder);
  const name = entry.name;
  const oldPath = folder + "/" + name;
  const newFolder = "disk1/新位置";
  const newPath = newFolder + "/" + name;
  fixture.cli(mirror, "checkout", entry.container_id);
  await writeFile(join(mirror, oldPath), "local edits before the move");
  await mkdir(join(mirror, folder, "本地空目录", "内层"), { recursive: true });
  const moved = fixture.cli(mirror, "patch", entry.container_id, "--folder", "/" + newFolder);
  assert.equal(moved.container_id, entry.container_id);
  const tracked = fixture.cli(mirror, "status").entries.find(item => item.path === oldPath);
  assert.deepEqual([tracked.container_id, tracked.state], [moved.container_id, "modified"]);

  const page = await browser.newPage();
  page.setDefaultTimeout(8_000);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
  await button("工作区").click();
  await row("disk0").click();
  await row("资料").click();
  const empty = page.getByRole("row").filter({ has: button("本地空目录") });
  await empty.getByRole("button", { name: "提交目录", exact: true }).click();
  await page.getByText("已创建 1 个空文件夹。", { exact: true }).waitFor();
  assert.ok((await stat(join(data, folder, "本地空目录", "内层"))).isDirectory());

  await button("提交当前目录").click();
  await dialog.getByRole("heading", { name: "目录提交结果" }).waitFor();
  assert.ok((await dialog.textContent()).includes("/" + newPath));
  assert.equal(fixture.list("/" + newFolder)[0].latest_version, 2);
  await button("关闭").click();

  const file = page.getByRole("row").filter({ has: button(name) });
  await file.getByRole("button", { name: "提交", exact: true }).click();
  await dialog.getByRole("heading", { name: "提交冲突" }).waitFor();
  assert.ok((await dialog.textContent()).includes(oldPath));
  assert.ok((await dialog.textContent()).includes("/" + newPath));
  assert.equal(fixture.list("/" + newFolder)[0].latest_version, 2);
  assert.equal(await readFile(join(mirror, oldPath), "utf8"), "local edits before the move");
  await button("追加到最新版").click();
  await page.getByText("已提交 v3 到 /" + newPath + "。", { exact: true }).waitFor();
  assert.equal(fixture.list("/" + newFolder)[0].latest_version, 3);

  await writeFile(join(mirror, oldPath), "another unsaved edit");
  await button("文件").click();
  await row("disk1").click();
  await row("新位置").click();
  await row(name).click();
  await page.locator(".history-list .version").last().getByRole("button").click();
  await dialog.getByRole("heading", { name: "本地文件有修改" }).waitFor();
  await assert.rejects(stat(join(mirror, newPath)), { code: "ENOENT" });
  await button("备份后恢复").click();
  const notice = page.getByText(/已恢复 v1 到工作区.*备份位于/);
  const message = await notice.textContent();
  assert.ok(message.includes(newPath));
  assert.equal(await readFile(message.split("，备份位于 ")[1], "utf8"), "another unsaved edit");
  assert.equal(await readFile(join(mirror, newPath), "utf8"), "published content");
  await assert.rejects(stat(join(mirror, oldPath)), { code: "ENOENT" });
  const [restored] = fixture.list("/" + newFolder);
  assert.deepEqual([restored.container_id, restored.latest_version], [moved.container_id, 3]);
});

test("desktop workspace in Chromium", { timeout: 100_000 }, async t => {
  const fixture = await startFixture(t);
  const { browser, entrance, folder, mirror, data } = fixture;
  const context = await browser.newContext();
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  const requests = observeApi(page);
  const button = name => page.getByRole("button", { name, exact: true });
  const row = name => page.locator("#rows").getByRole("button", { name, exact: true });
  const crumb = name => page.locator("#crumbs").getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");

  await t.test("one-time browser entry and the desktop mirror", async () => {
    const post = (route, body, origin = entrance.origin) => fetch(new URL(route, entrance), {
      method: "POST",
      headers: { "Content-Type": "application/json", Origin: origin },
      body: JSON.stringify(body),
    });
    const access = { token: entrance.hash.slice(1) };
    assert.equal((await post("/access", access, "http://127.0.0.1:1")).status, 403);
    assert.equal((await post("/api", { action: "session" })).status, 401);
    await page.goto(entrance.href, { waitUntil: "domcontentloaded" });
    await row("disk0").waitFor();
    const mark = await page.locator(".brand img").evaluate(async image => {
      await image.decode();
      return { src: image.getAttribute("src"), width: image.naturalWidth };
    });
    assert.equal(await page.locator('link[rel="icon"]').getAttribute("href"), mark.src);
    assert.equal(mark.width, 96);
    assert.deepEqual(requests("sync"), []);
    await assert.rejects(stat(join(mirror, folder, "原件.txt")), { code: "ENOENT" });
    assert.equal(new URL(page.url()).hash, "");
    const [cookie] = await context.cookies(entrance.origin);
    assert.ok(cookie?.httpOnly);
    assert.equal(cookie.sameSite, "Strict");
    assert.equal((await post("/access", access)).status, 401);
    await row("disk0").click();
    await row("资料").click();
    await button("同步此目录").click();
    await page.getByText("已同步 1 项到本地工作区。", { exact: true }).waitFor();
    assert.deepEqual(requests("sync").at(-1), { action: "sync", folder: "/" + folder });
    assert.equal(await readFile(join(mirror, folder, "原件.txt"), "utf8"), "published content");
    await button("工作区").click();
    await row("disk0").click();
    await row("资料").click();
    await page.getByText("没有本地变更。", { exact: true }).waitFor();
    assert.match(await page.locator("#bundle-warning").textContent(), /资料.*\.zxsignore/);
    await button("工作区").click();
  });

  await t.test("one-click upload uses the workspace path and tags are editable afterwards", async () => {
    const name = "新增.txt";
    const local = `${folder}/${name}`;
    await writeFile(join(mirror, local), "local draft");
    await button("刷新").click();
    await row("disk0").click();
    await row("资料").click();
    const draft = page.getByRole("row").filter({ has: button(name) });
    await draft.getByRole("button", { name: "提交", exact: true }).click();
    await row(name).waitFor({ state: "detached" });
    assert.ok(await dialog.isHidden());
    assert.deepEqual(requests("commit").at(-1), { action: "commit", path: local, expected_container: null, choice: "stop" });
    assert.equal(await readFile(join(data, local, "v000001", name), "utf8"), "local draft");

    await button("文件").click();
    await page.getByRole("searchbox", { name: "搜索文件名" }).fill(name);
    await row(name).click();
    const editTags = page.locator(".toolbar-actions").getByRole("button", { name: "添加标签" });
    await editTags.click();
    await dialog.locator("input[name=tags]").fill("重要，资料");
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    const entry = fixture.list(`/${folder}`).find(item => item.name === name);
    assert.deepEqual(new Set(entry.tags), new Set(["重要", "资料"]));
    assert.equal(entry.latest_version, 1);
    await editTags.click();
    await dialog.locator("input[name=tags]").fill("资料");
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    assert.deepEqual(fixture.list(`/${folder}`).find(item => item.name === name).tags, ["资料"]);
  });

  await t.test("directory submission keeps the tree, versions, and per-file conflicts", async () => {
    const original = folder + "/原件.txt";
    const missing = folder + "/新增.txt";
    const project = folder + "/新项目";
    const local = project + "/子目录/文件.txt";
    const bundle = project + "/需要打包.zip";
    const empty = project + "/空目录/子目录";
    await mkdir(join(mirror, project, "子目录"), { recursive: true });
    await mkdir(join(mirror, empty), { recursive: true });
    await mkdir(join(mirror, bundle));
    await writeFile(join(mirror, local), "nested file");
    await writeFile(join(mirror, bundle, ".zxsignore"), "");
    await writeFile(join(mirror, bundle, "成员.txt"), "bundle member");
    await writeFile(join(mirror, original), "local revision");
    await rm(join(mirror, missing));
    await fixture.updateOriginal("concurrent remote revision");

    await button("文件").click();
    await row("disk0").click();
    await button("同步此目录").waitFor();
    assert.equal(await button("新建文件夹").count(), 0);
    assert.ok(await page.locator("#submit-local").isHidden());
    await button("工作区").click();
    assert.ok(await page.locator("#submit-local").isHidden());
    await row("disk0").click();
    await button("提交当前目录").click();
    await dialog.getByRole("heading", { name: "目录提交结果" }).waitFor();
    assert.deepEqual(requests("commit_directory").at(-1), { action: "commit_directory", directory: "disk0" });
    assert.equal(await dialog.locator("input").count(), 0);
    assert.match(await dialog.textContent(), /已提交 2 项.*1 项待处理/);
    assert.match(await dialog.textContent(), /已忽略 disk0\/资料 中的 \.zxsignore/);
    assert.ok((await stat(join(data, empty))).isDirectory());
    assert.equal(await readFile(join(data, local, "v000001", "文件.txt"), "utf8"), "nested file");
    const archive = await readFile(join(data, bundle, "v000001", "需要打包.zip"));
    assert.equal(archive.subarray(30, 40).toString(), ".zxsignore");
    assert.ok(fixture.list("/" + folder).some(item => item.name === "新增.txt" && item.latest_version === 1));

    await button("处理冲突").click();
    await dialog.getByRole("heading", { name: "提交冲突" }).waitFor();
    await button("追加到最新版").click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await readFile(join(data, original, "v000003", "原件.txt"), "utf8"), "local revision");
    await button("提交当前目录").click();
    await dialog.getByRole("heading", { name: "目录提交结果" }).waitFor();
    assert.match(await dialog.textContent(), /没有待提交的变更/);
    assert.equal(fixture.list("/" + project + "/子目录")[0].latest_version, 1);
    await button("关闭").click();

    const next = project + "/分组/下一层/文件.txt";
    await mkdir(join(mirror, project, "分组", "下一层"), { recursive: true });
    await writeFile(join(mirror, next), "group submission");
    await button("工作区").click();
    await row("disk0").click();
    await row("资料").click();
    const group = page.getByRole("row").filter({ has: button("新项目") });
    const submitGroup = group.getByRole("button", { name: "提交目录", exact: true });
    assert.equal(await submitGroup.evaluate(control => getComputedStyle(control).borderTopWidth), "0px");
    await submitGroup.click();
    await page.getByText("已提交 1 项。", { exact: true }).waitFor();
    await row("新项目").waitFor();
    assert.deepEqual(requests("commit_directory").at(-1), { action: "commit_directory", directory: project });
    assert.equal(await readFile(join(data, next, "v000001", "文件.txt"), "utf8"), "group submission");
  });

  await t.test("bundle creation, nested browsing and submission stay in the browser", async () => {
    const bundle = "disk0/目录包";
    const renamed = bundle + ".zip";
    const nested = `${bundle}/子目录`;
    await mkdir(join(mirror, nested, "空目录"), { recursive: true });
    await mkdir(join(mirror, bundle, "node_modules"));
    await writeFile(join(mirror, nested, "成员.txt"), "packed member");
    await writeFile(join(mirror, bundle, "node_modules", "仅本地.txt"), "ignored member");
    await button("工作区").click();
    await row("disk0").waitFor();
    assert.ok(await page.locator("#init-bundle").isHidden());
    await row("disk0").click();
    const createMarker = button("创建 .zxsignore");
    await row("目录包").waitFor();
    assert.ok(await createMarker.isVisible());
    await assert.rejects(stat(join(mirror, "disk0/.zxsignore")), { code: "ENOENT" });

    await row("目录包").click();
    await createMarker.click();
    await page.getByText("已创建 .zxsignore。", { exact: true }).waitFor();
    assert.ok(await dialog.isHidden());
    assert.deepEqual(requests("init_bundle").at(-1), { action: "init_bundle", path: bundle });
    await crumb("目录包.zip").waitFor();
    await assert.rejects(stat(join(mirror, bundle)), { code: "ENOENT" });
    await row(".zxsignore").waitFor();
    assert.ok(await row("node_modules").isVisible());
    await crumb("disk0").click();
    await row("目录包.zip").click();
    await row("子目录").click();
    await row("成员.txt").waitFor();
    assert.ok(await button("提交").isHidden());
    await row("空目录").click();
    await page.getByText("此目录为空。", { exact: true }).waitFor();
    await page.keyboard.press("Backspace");
    await row("成员.txt").waitFor();
    await button("提交目录包").click();
    assert.equal(await dialog.locator("input").count(), 0);
    await dialog.getByRole("button", { name: "提交", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    assert.deepEqual(requests("commit").at(-1), { action: "commit", path: renamed, expected_container: null, choice: "stop" });
    assert.ok(await row("成员.txt").isVisible());
    const archive = await readFile(join(data, renamed, "v000001", "目录包.zip"));
    assert.equal(archive.subarray(30, 40).toString(), ".zxsignore");

    await button("文件").click();
    await row("disk0").click();
    const archivedBundle = page.getByRole("row").filter({ has: button("目录包.zip") });
    await archivedBundle.getByRole("button", { name: "移入回收站", exact: true }).waitFor();
    await row("目录包.zip").click();
    await button("恢复到工作区").waitFor();
    assert.equal(await button("检出并浏览").count(), 0);
    await button("恢复到工作区").click();
    await page.getByText(/已恢复 v1 到工作区/).waitFor();
    await button("工作区").click();
    await row("disk0").click();
    await row("目录包.zip").click();
    await row("子目录").waitFor();
    assert.deepEqual(requests("open"), []);
    assert.equal(await readFile(join(mirror, renamed, "node_modules", "仅本地.txt"), "utf8"), "ignored member");
  });

  await t.test("file and folder edits update the mirrored tree and preserve unsaved work", async () => {
    await button("文件").click();
    await row("disk0").click();
    await row("资料").click();
    const file = page.getByRole("row").filter({ has: button("原件.txt") });
    await file.getByRole("button", { name: "移动或重命名文件", exact: true }).click();
    await dialog.getByRole("textbox", { name: "名称" }).fill("新名称.txt");
    await dialog.getByRole("textbox", { name: "目录路径" }).fill("/disk0/移动后的文件");
    await button("保存").click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await readFile(join(mirror, "disk0/移动后的文件/新名称.txt"), "utf8"), "local revision");
    await assert.rejects(stat(join(mirror, folder, "原件.txt")), { code: "ENOENT" });
    const [movedFile] = fixture.list("/disk0/移动后的文件");
    assert.equal(movedFile.name, "新名称.txt");
    assert.equal(movedFile.latest_version, 3);

    const original = folder + "/新项目";
    const destination = "disk0/新位置/新项目名称";
    const empty = "空目录/子目录";
    const dirty = "分组/下一层/文件.txt";
    await writeFile(join(mirror, original, dirty), "local content pending submission");
    const directory = page.getByRole("row").filter({ has: button("新项目") });
    await directory.getByRole("button", { name: "移动或重命名文件夹", exact: true }).click();
    await dialog.getByRole("textbox", { name: "名称" }).fill("新项目名称");
    await dialog.getByRole("textbox", { name: "目录路径" }).fill("/disk0/新位置");
    await button("保存").click();
    await dialog.getByRole("heading", { name: "服务器已保存，本地镜像有待处理项" }).waitFor();
    assert.match(await dialog.textContent(), /分组\/下一层\/文件\.txt/);
    await assert.rejects(stat(join(mirror, destination, empty)), { code: "ENOENT" });
    assert.ok((await stat(join(mirror, original, empty))).isDirectory());
    assert.equal(await readFile(join(mirror, destination, "子目录/文件.txt"), "utf8"), "nested file");
    assert.equal(await readFile(join(mirror, original, dirty), "utf8"), "local content pending submission");
    assert.equal(await readFile(join(data, destination, dirty, "v000001", "文件.txt"), "utf8"), "group submission");
    await button("关闭").click();

    await crumb("disk0").click();
    await row("新位置").click();
    await row("新项目名称").click();
    await button("同步此目录").click();
    await button("同步此目录").waitFor();
    await page.waitForFunction(() => !document.querySelector("#sync").disabled);
    assert.ok((await stat(join(mirror, destination, empty))).isDirectory());
    if (await dialog.isVisible()) await button("关闭").click();
    const bundle = page.getByRole("row").filter({ has: button("需要打包.zip") });
    await bundle.getByRole("button", { name: "移动或重命名目录包", exact: true }).click();
    assert.equal(await dialog.getByRole("textbox", { name: "名称" }).inputValue(), "需要打包.zip");
    await dialog.getByRole("textbox", { name: "名称" }).fill("改名后的目录包.zip");
    await button("保存").click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await readFile(join(mirror, destination, "改名后的目录包.zip/成员.txt"), "utf8"), "bundle member");
    assert.ok(fixture.list("/" + destination).some(item => item.name === "改名后的目录包.zip"));
  });

  await t.test("the active browser session reconnects after server restart", async () => {
    await fixture.restart();
    await button("文件").click();
    await row("disk0").click();
    await row(folder.split("/").at(-1)).waitFor();
    assert.ok(await dialog.isHidden());
    assert.deepEqual(errors, []);
  });

  await t.test("a pending search invalidates the previous page cursor", async () => {
    const route = "**/api";
    let startSearch;
    let releaseSearch;
    const started = new Promise(ready => { startSearch = ready; });
    const pending = new Promise(ready => { releaseSearch = ready; });
    const target = "新名称.txt";
    await page.route(route, async intercepted => {
      const { action, filter } = intercepted.request().postDataJSON();
      if (action !== "list") return intercepted.continue();
      if (filter.q === target && !filter.cursor) {
        startSearch();
        await pending;
      }
      if (filter.folder !== "/disk0") return intercepted.continue();
      const response = await intercepted.fetch();
      const data = await response.json();
      await intercepted.fulfill({ response, json: { ...data, next_cursor: "previous-page" } });
    });
    try {
      await button("文件").click();
      await row("disk0").click();
      const more = button("加载下一页");
      await more.waitFor();
      await page.getByRole("searchbox", { name: "搜索文件名" }).fill(target);
      await Promise.race([started, delay(5_000).then(() => assert.fail("search did not start"))]);
      assert.ok(await more.isHidden());
      releaseSearch();
      await row(target).waitFor();
      assert.equal(await page.locator("#rows tr").count(), 1);
    } finally {
      releaseSearch();
      await page.unroute(route);
    }
  });

  await t.test("selecting a workspace preserves files and tracking in the previous directory", async () => {
    const newName = "我的本地工作区";
    const target = join(fixture.root, newName);
    const pending = "disk0/新草稿.txt";
    await mkdir(target);
    await writeFile(join(mirror, pending), "unsubmitted local content");
    const index = await readFile(join(mirror, ".zxs", "workspace.sqlite"));
    const serverFileCount = fixture.list("/disk0").length;

    await button("工作区").click();
    await button("选择工作区").click();
    const path = dialog.getByRole("textbox", { name: "工作区目录" });
    assert.equal(await path.inputValue(), mirror);
    await path.fill(target);
    await dialog.getByRole("button", { name: "保存", exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    await crumb(newName).waitFor();
    assert.equal(await readFile(join(mirror, pending), "utf8"), "unsubmitted local content");
    assert.deepEqual(await readFile(join(mirror, ".zxs", "workspace.sqlite")), index);
    assert.equal(fixture.status().entries.length, 0);
    assert.equal(fixture.list("/disk0").length, serverFileCount);
    assert.deepEqual(errors, []);
  });
});
