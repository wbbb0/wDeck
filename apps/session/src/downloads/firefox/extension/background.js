"use strict";

const menuId = "wdeck-download";
const title = "用 wDeck 下载";

browser.runtime.onInstalled.addListener(() => {
  browser.menus.create({
    id: menuId,
    title,
    contexts: ["link"],
    targetUrlPatterns: ["http://*/*", "https://*/*"],
  });
});

async function offer(link) {
  if (typeof link !== "string" || link.length > 16384 || !/^https?:\/\//i.test(link)) {
    return false;
  }
  const url = new URL(link);
  if (url.username || url.password || !url.hostname) {
    return false;
  }
  url.hash = "";
  const response = await browser.runtime.sendNativeMessage("wdeck.downloads", {url: url.href});
  return response?.accepted === true;
}

browser.menus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== menuId || tab?.incognito !== false || !(tab.id >= 0)) {
    return;
  }
  const accepted = await offer(info.linkUrl).catch(() => false);
  // A lost reply does not prove rejection. Leave the original link untouched.
  const tabId = tab.id;
  await Promise.allSettled([
    browser.action.setBadgeText({tabId, text: accepted ? "" : "!"}),
    browser.action.setTitle({
      tabId,
      title: accepted ? title : "未确认接收，请检查 wDeck 或复制链接手动添加",
    }),
  ]);
});
