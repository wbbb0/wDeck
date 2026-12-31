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
  let puts = 0, finishes = 0;
  await page.route("**/api", async route => {
    const data = route.request().postDataJSON();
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
  await upload();
  await page.getByRole("button", {name: "重试 / 查询"}).click();
  await page.getByText("已完成 · 设备已确认").waitFor();
  await page.locator("#items").getByText("receipt.bin").waitFor();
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
  // Hold the 25th group on the wire through pagination and page closure.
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

try {
  await receipts();
  await pages();
  console.log("Browser upload receipts and queue controls passed");
} catch (error) {
  console.error(String(error.stack).replaceAll(url.pathname, "/…/"));
  process.exitCode = 1;
} finally {
  await browser.close();
}
