"use strict";

// No content scripts. Read fresh browser metadata only on a native request.
function normalTab(tab) {
  if (tab.incognito !== false || tab.hidden || !tab.url) return null;
  const url = tab.url.split(/[?#]/, 1)[0];
  if (url.length > 512 || !/^https?:\/\/[^/@]+\//.test(url)
      || /[^\x21-\x7e]|\\/.test(url)) return null;
  const label = tab.title || "";
  // A loading or untitled tab can show a URL without its scheme.
  const address = label.includes("://") || /[?#]/.test(label);
  const title = address ? "" :
    Array.from(label.slice(0, 192)).slice(0, 96).join("").replace(/[\p{C}\s]/gu, " ");
  return {window: tab.windowId, tab: tab.id, active: tab.active, title, url};
}

async function listTabs(offset) {
  const tabs = await browser.tabs.query({windowType: "normal"});
  const rows = [];
  let skipped = 0;
  for (const tab of tabs) {
    const row = normalTab(tab);
    if (!row || skipped++ < offset) continue;
    if (rows.length === 6) return {rows, more: true};
    rows.push(row);
  }
  return {rows, more: false};
}

const port = browser.runtime.connectNative("org.tdlinux.tabs");
port.onMessage.addListener(async (request) => {
  if (request?.op !== "tabs" || !Number.isSafeInteger(request.offset)
      || request.offset < 0 || request.offset > 65535) return;
  try {
    port.postMessage(await listTabs(request.offset));
  } catch {
    port.postMessage({error: true});
  }
});
