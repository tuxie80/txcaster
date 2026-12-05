// TxCaster Bridge — Manifest V3 Background Stream Detector
// Passively sniffs HLS (.m3u8), DASH (.mpd), and progressive video streams along with
// their live Referer / Origin / Cookie / User-Agent / Authorization headers so TxCaster
// can relay login-protected streams (volej.tv, sports portals, etc.) straight to Smart TVs.

const MAX_STREAMS_PER_TAB = 16;
const FORWARDED_HEADERS = new Set([
  "referer",
  "origin",
  "user-agent",
  "cookie",
  "authorization",
]);

const IGNORE_URL_PATTERNS = [
  /\.ts(\?|$)/i,
  /\.m4s(\?|$)/i,
  /\.cmf[va](\?|$)/i,
  /\.vtt(\?|$)/i,
  /\.srt(\?|$)/i,
  /\.key(\?|$)/i,
  /\.jpe?g(\?|$)/i,
  /\.png(\?|$)/i,
  /\.webp(\?|$)/i,
  /\.svg(\?|$)/i,
  /\.css(\?|$)/i,
  /\.js(\?|$)/i,
  /(^|[/_-])(seg|chunk|frag|fragment|init)[_-]?\d*\.(mp4|m4v|m4a)/i,
  /doubleclick\.net|googlesyndication\.com|google-analytics\.com|datadoghq/i,
  /^https?:\/\/(127\.0\.0\.1|localhost)(:|\/)/i,
];

// In-memory cache (also mirrored into chrome.storage.session so MV3 SW sleeps never lose streams)
const tabStreams = new Map();
// Short-lived map requestId -> { url, headers, tabId } to pair onBeforeSendHeaders + onHeadersReceived
const pendingHeaders = new Map();

function classifyUrl(url) {
  if (!url || !/^https?:\/\//i.test(url)) return null;
  for (const re of IGNORE_URL_PATTERNS) {
    if (re.test(url)) return null;
  }
  const lower = url.toLowerCase();
  if (/\.m3u8(\?|$|#)|[?&](format|type)=m3u8/i.test(lower)) {
    const isVariant = /(^|[/_-])(chunklist|media|sub|variant|level|track)[_-]?[^/]*\.m3u8/i.test(lower);
    const isMaster = !isVariant && /(master|playlist|index|manifest|live)\.m3u8/i.test(lower);
    return {
      kind: "HLS",
      role: isMaster ? "MASTER" : isVariant ? "VARIANT" : "HLS",
      priority: isMaster ? 100 : isVariant ? 70 : 85,
    };
  }
  if (/\.mpd(\?|$|#)|\.ism\/manifest/i.test(lower)) {
    return { kind: "DASH", role: "MASTER", priority: 90 };
  }
  if (/\.(mp4|m4v|webm|mkv|flv)(\?|$|#)/i.test(lower)) {
    return { kind: "VIDEO", role: "FILE", priority: 60 };
  }
  return null;
}

function shortPathLabel(url) {
  try {
    const u = new URL(url);
    const segs = u.pathname.split("/").filter(Boolean);
    if (segs.length >= 2) {
      return segs.slice(-2).join("/");
    }
    return segs[0] || u.hostname;
  } catch {
    return url;
  }
}

function dedupeKeyForUrl(url) {
  try {
    const u = new URL(url);
    // Deduplicate identical playlist paths whose query token refreshes (keeps newest auth token!)
    return `${u.origin}${u.pathname}`;
  } catch {
    return url;
  }
}

function classifyContentType(ct) {
  if (!ct) return null;
  const lower = ct.toLowerCase();
  if (lower.includes("mpegurl") || lower.includes("vnd.apple.mpegurl")) {
    return { kind: "HLS", priority: 95 };
  }
  if (lower.includes("dash+xml")) {
    return { kind: "DASH", priority: 90 };
  }
  if (lower.startsWith("video/mp4") || lower.startsWith("video/webm") || lower.startsWith("video/x-matroska")) {
    return { kind: "VIDEO", priority: 55 };
  }
  return null;
}

function extractHeaders(rawHeaders) {
  const out = {};
  if (!Array.isArray(rawHeaders)) return out;
  for (const h of rawHeaders) {
    if (!h || !h.name || !h.value) continue;
    const lower = h.name.toLowerCase();
    if (FORWARDED_HEADERS.has(lower)) {
      out[h.name] = h.value;
    }
  }
  return out;
}

async function persistTabStreams(tabId, list) {
  if (!chrome.storage?.session) return;
  try {
    await chrome.storage.session.set({ [`tab_${tabId}`]: list });
  } catch {
    // Ignore session storage errors on older browsers
  }
}

async function loadTabStreams(tabId) {
  if (tabStreams.has(tabId)) {
    return tabStreams.get(tabId);
  }
  if (chrome.storage?.session) {
    try {
      const key = `tab_${tabId}`;
      const res = await chrome.storage.session.get(key);
      if (Array.isArray(res[key])) {
        tabStreams.set(tabId, res[key]);
        return res[key];
      }
    } catch {
      // Ignore
    }
  }
  return [];
}

function updateBadge(tabId, count) {
  if (tabId < 0) return;
  try {
    chrome.action.setBadgeText({ tabId, text: count > 0 ? String(count) : "" });
    chrome.action.setBadgeBackgroundColor({ tabId, color: "#f59e0b" });
    if (chrome.action.setBadgeTextColor) {
      chrome.action.setBadgeTextColor({ tabId, color: "#111317" });
    }
  } catch {
    // Tab may already be closed
  }
}

async function recordStream(tabId, url, kind, role, priority, headers) {
  if (tabId < 0) return;
  const list = [...(await loadTabStreams(tabId))];

  let host = "stream";
  try {
    host = new URL(url).hostname.replace(/^www\./, "");
  } catch {}

  const key = dedupeKeyForUrl(url);
  const existingIdx = list.findIndex((item) => (item.key || dedupeKeyForUrl(item.url)) === key);
  const entry = {
    key,
    url,
    shortPath: shortPathLabel(url),
    kind,
    role: role || kind,
    priority,
    host,
    headers,
    detectedAt: Date.now(),
  };

  if (existingIdx >= 0) {
    // Refresh URL/token & headers while preserving highest priority
    entry.priority = Math.max(entry.priority, list[existingIdx].priority);
    entry.headers = { ...list[existingIdx].headers, ...headers };
    list[existingIdx] = entry;
  } else {
    list.push(entry);
  }

  // Sort by priority desc, then newest first
  list.sort((a, b) => b.priority - a.priority || b.detectedAt - a.detectedAt);
  if (list.length > MAX_STREAMS_PER_TAB) {
    list.length = MAX_STREAMS_PER_TAB;
  }

  tabStreams.set(tabId, list);
  await persistTabStreams(tabId, list);
  updateBadge(tabId, list.length);
}

function onBeforeSendHeaders(details) {
  if (details.tabId < 0 || !details.url) return;
  const headers = extractHeaders(details.requestHeaders);
  const hit = classifyUrl(details.url);
  if (hit) {
    recordStream(details.tabId, details.url, hit.kind, hit.role, hit.priority, headers);
  } else {
    // Remember headers briefly in case onHeadersReceived reveals an HLS/DASH MIME type
    pendingHeaders.set(details.requestId, {
      tabId: details.tabId,
      url: details.url,
      headers,
      ts: Date.now(),
    });
    if (pendingHeaders.size > 300) {
      const cutoff = Date.now() - 15000;
      for (const [id, v] of pendingHeaders) {
        if (v.ts < cutoff) pendingHeaders.delete(id);
      }
    }
  }
}

function onHeadersReceived(details) {
  const cached = pendingHeaders.get(details.requestId);
  if (cached) pendingHeaders.delete(details.requestId);
  if (details.tabId < 0 || !details.url) return;
  for (const re of IGNORE_URL_PATTERNS) {
    if (re.test(details.url)) return;
  }
  const ctHeader = (details.responseHeaders || []).find(
    (h) => h.name && h.name.toLowerCase() === "content-type"
  );
  const hit = classifyContentType(ctHeader?.value);
  if (hit) {
    recordStream(
      details.tabId,
      details.url,
      hit.kind,
      hit.kind,
      hit.priority,
      cached?.headers || {}
    );
  }
}

const filter = { urls: ["<all_urls>"] };
try {
  chrome.webRequest.onBeforeSendHeaders.addListener(onBeforeSendHeaders, filter, [
    "requestHeaders",
    "extraHeaders",
  ]);
} catch {
  // Firefox does not accept "extraHeaders"
  chrome.webRequest.onBeforeSendHeaders.addListener(onBeforeSendHeaders, filter, [
    "requestHeaders",
  ]);
}
chrome.webRequest.onHeadersReceived.addListener(onHeadersReceived, filter, [
  "responseHeaders",
]);

// Reset detected stream list when user navigates a tab to a new page
chrome.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (changeInfo.url) {
    tabStreams.delete(tabId);
    chrome.storage?.session?.remove(`tab_${tabId}`).catch(() => {});
    updateBadge(tabId, 0);
  }
});

chrome.tabs.onRemoved.addListener((tabId) => {
  tabStreams.delete(tabId);
  chrome.storage?.session?.remove(`tab_${tabId}`).catch(() => {});
});

// Messaging with popup.js
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg?.type === "GET_STREAMS" && typeof msg.tabId === "number") {
    loadTabStreams(msg.tabId).then((streams) => sendResponse({ streams }));
    return true;
  }
  if (msg?.type === "CLEAR_STREAMS" && typeof msg.tabId === "number") {
    tabStreams.delete(msg.tabId);
    chrome.storage?.session?.remove(`tab_${msg.tabId}`).catch(() => {});
    updateBadge(msg.tabId, 0);
    sendResponse({ ok: true });
    return false;
  }
  return false;
});
