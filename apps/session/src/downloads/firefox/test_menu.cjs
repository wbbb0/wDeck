"use strict";

// No browser or network. Supply only the browser capabilities the menu needs.
const assert = require("node:assert/strict");
const test = require("node:test");
const manifest = require("./extension/manifest.json");

test("only an explicit public HTTP(S) link click offers a candidate", async () => {
  assert.deepEqual(manifest.permissions, ["menus", "nativeMessaging"]);
  assert.equal(manifest.incognito, "not_allowed");
  let install, click, menu, badge, response;
  const offers = [];
  global.browser = {
    runtime: {
      onInstalled: {addListener: fn => { install = fn; }},
      async sendNativeMessage(host, message) {
        offers.push({host, message});
        if (response instanceof Error) throw response;
        return response;
      },
    },
    menus: {
      create: config => { menu = config; },
      onClicked: {addListener: fn => { click = fn; }},
    },
    action: {
      async setBadgeText(config) { badge = config; },
      async setTitle() {},
    },
  };
  require("./extension/background.js");
  install();
  assert.equal(menu.title, "用 wDeck 下载");
  assert.deepEqual(menu.contexts, ["link"]);
  assert.deepEqual(menu.targetUrlPatterns, ["http://*/*", "https://*/*"]);
  const linkUrl = "https://example.invalid/file?signature=A%2fb&x=1#private";
  const info = {menuItemId: menu.id, linkUrl, pageUrl: "https://other.invalid/"};
  const tab = {id: 3, incognito: false};
  await click(info, {...tab, incognito: true});
  await click(info, undefined);
  await click(info, {id: tab.id});
  await click({...info, menuItemId: "other"}, tab);
  for (const linkUrl of [undefined, "file:///tmp/a", "blob:https://example.invalid/a",
                         "javascript:void(0)", "https://user:pass@example.invalid/",
                         "https://[broken", "http://example.invalid/" + "x".repeat(16384)]) {
    await click({...info, linkUrl}, tab);
  }
  assert.deepEqual(offers, []);
  for (response of [new Error("host unavailable"), {accepted: false}, undefined, {accepted: true}]) {
    await click(info, tab);
    assert.deepEqual(badge, {tabId: 3, text: response?.accepted ? "" : "!"});
    assert.deepEqual(offers.splice(0), [{
      host: "wdeck.downloads",
      message: {url: linkUrl.split("#")[0]},
    }]);
  }
});
