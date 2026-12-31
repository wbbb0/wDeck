// Launched by the isolated browser_uploads test. Only fault-inject replies
// after the real HTTP server accepted them; never log the temporary URL.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
const { chromium } = createRequire(import.meta.url)("playwright");
const url = new URL(process.env.WDECK_TEST_URL);
assert.equal(url.hostname, "127.0.0.1");
const browser = await chromium.launch({ executablePath: process.env.WDECK_TEST_CHROMIUM });
const files = (page, first, count) => page.locator("#file-input").evaluate((input, [first, count]) => {
  const data = new DataTransfer();
  for (let i = first; i < first + count; ++i) data.items.add(new File(["x"], "item-" + i));
  input.files = data.files;
  input.dispatchEvent(new Event("change", { bubbles: true }));
}, [first, count]);

async function open(options) {
  const page = await browser.newPage(options);
  page.setDefaultTimeout(10000);
  await page.goto(url.href);
  await page.locator("#items .file-title").first().click();
  await page.locator("#directory-actions button").first().waitFor();
  return page;
}

async function receipts() {
  const page = await open({ viewport: {width: 1280, height: 800} });
  const requests = [];
  let puts = 0, finishes = 0, lists = 0, releaseList;
  await page.route("**/api", async route => {
    const data = route.request().postDataJSON();
    if (data.op === "list" && ++lists === 1) {
      const response = await route.fetch();
      assert.equal(response.status(), 200);
      releaseList = () => route.fulfill({response});
      return;
    }
    if (data.op === "begin") requests.push(data.request);
    if (data.op === "begin" && requests.length === 1 || data.op === "finish" && ++finishes === 1) {
      const response = await route.fetch();
      assert.equal(response.status(), 200);
      await route.abort();
    } else await route.continue();
  });
  await page.route("**/put/*", async route => {
    puts++;
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    await route.abort();
  });
  const upload = () => page.locator("#file-input").setInputFiles({
    name: "receipt.bin", mimeType: "application/octet-stream", buffer: Buffer.from("upload"),
  });
  // Delay an actual old snapshot across publication, then require exactly
  // one follow-up list to reveal the new file.
  await page.locator("#refresh").click();
  for (let n = 0; !releaseList && n < 100; n++) await new Promise(resolve => setTimeout(resolve, 50));
  assert.ok(releaseList);
  await upload();
  await page.getByRole("button", {name: "重试 / 查询"}).click();
  await page.getByText("已完成 · 设备已确认").waitFor();
  assert.equal(lists, 1);
  await releaseList();
  await page.locator("#items").getByText("receipt.bin").waitFor();
  assert.equal(lists, 2);
  assert.equal(requests.length, 2);
  assert.equal(requests[0], requests[1]);
  assert.equal(puts, 1);
  assert.equal(finishes, 1);
  // Reusing a destination name is a real server rejection. Dismissing the
  // record must neither upload another body nor delete the published file.
  await upload();
  await page.locator(".transfer").getByText(/^失败/).waitFor();
  await page.getByRole("button", {name: "查看目标"}).click();
  await page.getByRole("button", {name: "移除记录"}).click();
  await page.locator("#items").getByText("receipt.bin").waitFor();
  assert.equal(puts, 1);
  // Neither a private path nor a duplicate needs a second status query.
  let rejected, extraQueries = 0;
  await page.route("**/api", async route => {
    const {op} = route.request().postDataJSON();
    if (op === "manifest") {
      const response = await route.fetch();
      rejected = response.status();
      return route.fulfill({response});
    }
    if (rejected && op === "status") { extraQueries++; return route.abort(); }
    return route.continue();
  });
  for (const [names, code, message] of [
    [["file", "FILE"], 409, "清单中的文件名或目录重复"],
    [[".trash/file"], 400, "请求无效"],
  ]) {
    rejected = null;
    await page.locator("#folder-input").evaluate((input, names) => {
      const data = new DataTransfer();
      for (const name of names) data.items.add(new File(["x"], name));
      input.files = data.files;
      for (const file of input.files) Object.defineProperty(file, "webkitRelativePath", {value: "folder/" + file.name});
      input.dispatchEvent(new Event("change", { bubbles: true }));
    }, names);
    await page.getByText("失败 · " + message).waitFor();
    assert.equal(rejected, code);
  }
  assert.equal(extraQueries, 0);
  assert.equal(puts, 1);
  await page.close();
}

async function pages() {
  const page = await open({ viewport: {width: 375, height: 740}, hasTouch: true, isMobile: true });
  assert.equal(await page.locator(".transfer").count(), 0);
  await page.route("**/api", async route => {
    const data = route.request().postDataJSON();
    if (data.op === "begin" && Number(data.name.slice(5)) <= 24) return route.abort();
    return route.continue();
  });
  // Freeze the 25th group only for deterministic pagination checks.
  await page.evaluate(() => {
    const send = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.send = function(body) {
      window.testUpload = this.upload;
      return send.call(this, body);
    };
  });
  let held;
  await page.route("**/put/*", route => { held = route; });
  await files(page, 1, 24);
  await page.locator("#queue-summary").getByText("中断 24").waitFor();
  assert.equal(await page.locator(".transfer").count(), 24);
  await files(page, 25, 1);
  await page.locator(".transfer.current").getByText("正在传输").waitFor();
  const pinned = page.locator(".transfer.current strong");
  assert.equal(await pinned.textContent(), "item-25");
  await page.locator("#queue-next").tap();
  assert.equal(await page.locator("#queue-page").textContent(), "2 / 2");
  assert.equal(await page.locator(".transfer").count(), 2);
  await page.locator(".transfer:not(.current)").getByRole("button", {name: "重试 / 查询"}).tap();
  await page.getByText("等待核对").waitFor();
  await files(page, 26, 2023);
  await page.locator("#queue-count").getByText("2048").waitFor();
  assert.equal(await page.locator(".transfer").count(), 24);
  assert.equal(await page.locator("#queue-page").textContent(), "2 / 89");
  await page.locator("#queue-next").press("Enter");
  await page.locator("#queue-page").getByText("3 / 89").waitFor();
  const cancel = page.locator(".transfer:not(.current)").last().getByRole("button", {name: "取消"});
  await cancel.scrollIntoViewIfNeeded();
  await cancel.focus();
  const list = page.locator("#queue-list");
  assert.ok(await list.evaluate(node => node.scrollTop > 0 && node.scrollWidth <= node.clientWidth));
  const box = await pinned.boundingBox(), bounds = await list.boundingBox();
  assert.ok(box.y >= bounds.y && box.y + box.height <= bounds.y + bounds.height);
  const before = await list.evaluate(node => {
    const value = Number(!node.querySelector("progress").value);
    window.testUpload.dispatchEvent(new ProgressEvent("progress", { loaded: value }));
    return { top: node.scrollTop, value };
  });
  await page.waitForFunction(value => document.querySelector(".transfer.current progress").value === value, before.value);
  assert.ok(await cancel.evaluate(node => node === document.activeElement));
  assert.equal(await list.evaluate(node => node.scrollTop), before.top);
  assert.equal(await page.locator("#queue-page").textContent(), "3 / 89");
  await cancel.press("Enter");
  await page.locator("#queue-summary").getByText("已取消 1").waitFor();
  assert.equal(await pinned.textContent(), "item-25");
  assert.ok(held);
  await page.close();
}

async function closeDuringUpload() {
  // No interception here. Slow a real PUT so the Rust test can observe the
  // partial bytes independently of Chromium's progress events.
  const page = await open({ viewport: {width: 1280, height: 800} });
  const client = await page.context().newCDPSession(page);
  await client.send("Network.enable");
  await client.send("Network.emulateNetworkConditions", {
    offline: false, latency: 0, uploadThroughput: 1024 * 1024, downloadThroughput: -1,
  });
  const begin = page.waitForResponse(response => response.request().method() === "POST" &&
    response.request().postDataJSON().op === "begin");
  await page.locator("#file-input").evaluate(input => {
    const data = new DataTransfer();
    data.items.add(new File([new Uint8Array(8 * 1024 * 1024)], "partial.bin"));
    input.files = data.files; input.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const {group} = await (await begin).json();
  await page.waitForFunction(() => {
    const progress = document.querySelector(".transfer.current progress");
    return progress && progress.value >= 1024 * 1024 && progress.value < progress.max;
  });
  await page.close();
  // Before closing the browser, verify the original slot is available again
  // and still requires a body. An outstanding PUT would keep returning 429.
  const post = op => fetch(new URL("api", url), {
    method: "POST", headers: {"Content-Type": "application/json"},
    body: JSON.stringify({op, group, ...(op === "slot" ? {index: 0} : {})}),
  });
  let response = await post("slot");
  for (let n = 0; response.status === 429 && n < 50; n++) {
    await response.body.cancel();
    await new Promise(resolve => setTimeout(resolve, 50));
    response = await post("slot");
  }
  assert.equal(response.status, 200);
  assert.ok((await response.json()).ticket);
  const status = await (await post("status")).json();
  assert.equal(status.state, "ready");
  assert.equal(status.completed, 0);
  assert.equal(status.received, 0);
}

try {
  await receipts();
  await pages();
  await closeDuringUpload();
  console.log("Browser upload receipts and queue controls passed");
} catch (error) {
  console.error(String(error.stack).replaceAll(url.pathname, "/…/"));
  process.exitCode = 1;
} finally {
  await browser.close();
}
