const DEFAULT_PORT = 8200;

let activeTab = null;
let bridgeOnline = false;
let currentPort = DEFAULT_PORT;

const statusLine = document.getElementById("status-line");
const portInput = document.getElementById("port-input");
const permBanner = document.getElementById("perm-banner");
const grantPermBtn = document.getElementById("grant-perm-btn");
const nowPlayingBar = document.getElementById("now-playing");
const npText = document.getElementById("np-text");
const stopBtn = document.getElementById("stop-btn");
const refreshBtn = document.getElementById("refresh-btn");
const clearBtn = document.getElementById("clear-btn");
const streamListEl = document.getElementById("stream-list");
const emptyStateEl = document.getElementById("empty-state");
const toastEl = document.getElementById("toast");

function showToast(msg, isError = false) {
  toastEl.textContent = msg;
  toastEl.classList.toggle("error", isError);
  toastEl.classList.remove("hidden");
  clearTimeout(showToast._t);
  showToast._t = setTimeout(() => toastEl.classList.add("hidden"), 3200);
}

function apiBase() {
  return `http://127.0.0.1:${currentPort}`;
}

async function checkBridgeStatus() {
  try {
    const resp = await fetch(`${apiBase()}/api/status`, {
      method: "GET",
      signal: AbortSignal.timeout(1500),
    });
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    bridgeOnline = true;
    const tvLabel = data.selected_tv ? ` · TV: ${data.selected_tv}` : " · No TV selected";
    statusLine.textContent = `Connected (v${data.version || "?"})${tvLabel}`;
    statusLine.className = "status-line status-ok";

    const active = ["PLAYING", "PAUSED_PLAYBACK", "CONNECTING", "TRANSITIONING"].includes(
      data.playback_state
    );
    if (active) {
      npText.textContent = `${data.playback_state}: ${data.current_title || "Active stream"}`;
      nowPlayingBar.classList.remove("hidden");
    } else {
      nowPlayingBar.classList.add("hidden");
    }
  } catch {
    bridgeOnline = false;
    statusLine.textContent = "TxCaster not detected — launch TxCaster first";
    statusLine.className = "status-line status-offline";
    nowPlayingBar.classList.add("hidden");
  }
  updateCastButtonsDisabled();
}

function updateCastButtonsDisabled() {
  for (const btn of document.querySelectorAll(".js-cast-btn")) {
    btn.disabled = !bridgeOnline;
  }
}

async function castStream(stream, target) {
  const payload = {
    url: stream.url,
    title: activeTab?.title || stream.host || "Web Stream",
    page_url: activeTab?.url || null,
    headers: stream.headers || {},
    target,
    autoplay: true,
  };

  try {
    const resp = await fetch(`${apiBase()}/api/cast`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok || data.ok === false) {
      throw new Error(data.error || `HTTP ${resp.status}`);
    }
    showToast(
      target === "local"
        ? "Sent to TxCaster Local Player!"
        : "Casting to TV! Tip: pause the video in this tab so CDNs don't kick the TV."
    );
    setTimeout(checkBridgeStatus, 900);
  } catch (err) {
    showToast(`Failed to reach TxCaster: ${err.message}`, true);
  }
}

function renderStreams(streams) {
  streamListEl.innerHTML = "";
  if (!streams || streams.length === 0) {
    emptyStateEl.classList.remove("hidden");
    return;
  }
  emptyStateEl.classList.add("hidden");

  for (const stream of streams) {
    const card = document.createElement("div");
    card.className = "stream-card";

    const top = document.createElement("div");
    top.className = "card-top";

    const badge = document.createElement("span");
    badge.className =
      "badge " +
      (stream.kind === "HLS"
        ? "badge-hls"
        : stream.kind === "DASH"
        ? "badge-dash"
        : "badge-video");
    badge.textContent = stream.kind;
    top.appendChild(badge);

    if (stream.role === "MASTER") {
      const mb = document.createElement("span");
      mb.className = "badge badge-master";
      mb.textContent = "MASTER";
      mb.title = "Adaptive master playlist (recommended — TxCaster auto-selects highest quality)";
      top.appendChild(mb);
    } else if (stream.role === "VARIANT") {
      const vb = document.createElement("span");
      vb.className = "badge badge-variant";
      vb.textContent = "VARIANT";
      vb.title = "Single quality variant playlist";
      top.appendChild(vb);
    }

    const hdrKeys = Object.keys(stream.headers || {}).map((k) => k.toLowerCase());
    if (hdrKeys.includes("cookie") || hdrKeys.includes("authorization")) {
      const auth = document.createElement("span");
      auth.className = "badge badge-hdr";
      auth.textContent = "AUTH";
      auth.title = "Session cookies / authorization header captured";
      top.appendChild(auth);
    }
    if (hdrKeys.includes("referer")) {
      const ref = document.createElement("span");
      ref.className = "badge badge-hdr";
      ref.textContent = "REF";
      ref.title = `Referer: ${stream.headers.Referer || stream.headers.referer}`;
      top.appendChild(ref);
    }

    const host = document.createElement("span");
    host.className = "host-label";
    host.textContent = stream.host || "";
    top.appendChild(host);
    card.appendChild(top);

    const pathTitle = document.createElement("div");
    pathTitle.className = "path-title";
    pathTitle.textContent = stream.shortPath || stream.url;
    pathTitle.title = stream.url;
    card.appendChild(pathTitle);

    const urlEl = document.createElement("div");
    urlEl.className = "url-text";
    urlEl.textContent = stream.url;
    urlEl.title = stream.url;
    card.appendChild(urlEl);

    const actions = document.createElement("div");
    actions.className = "card-actions";

    const tvBtn = document.createElement("button");
    tvBtn.className = "btn btn-primary js-cast-btn";
    tvBtn.textContent = "Cast to TV";
    tvBtn.disabled = !bridgeOnline;
    tvBtn.addEventListener("click", () => castStream(stream, "tv"));
    actions.appendChild(tvBtn);

    const localBtn = document.createElement("button");
    localBtn.className = "btn js-cast-btn";
    localBtn.textContent = "Play Local";
    localBtn.disabled = !bridgeOnline;
    localBtn.addEventListener("click", () => castStream(stream, "local"));
    actions.appendChild(localBtn);

    const copyBtn = document.createElement("button");
    copyBtn.className = "btn btn-copy";
    copyBtn.textContent = "Copy";
    copyBtn.title = "Copy stream URL";
    copyBtn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(stream.url);
        showToast("Stream URL copied to clipboard");
      } catch {
        showToast("Clipboard copy failed", true);
      }
    });
    actions.appendChild(copyBtn);

    card.appendChild(actions);
    streamListEl.appendChild(card);
  }
}

async function refreshStreams() {
  if (!activeTab?.id) return;
  chrome.runtime.sendMessage({ type: "GET_STREAMS", tabId: activeTab.id }, (resp) => {
    renderStreams(resp?.streams || []);
  });
}

stopBtn.addEventListener("click", async () => {
  try {
    await fetch(`${apiBase()}/api/stop`, { method: "POST" });
    showToast("Stop command sent to TxCaster");
    setTimeout(checkBridgeStatus, 500);
  } catch {
    showToast("Could not stop TxCaster", true);
  }
});

refreshBtn.addEventListener("click", async () => {
  await checkHostPermissions();
  await checkBridgeStatus();
  await refreshStreams();
  showToast("Refreshed status & streams");
});

clearBtn.addEventListener("click", () => {
  if (!activeTab?.id) return;
  chrome.runtime.sendMessage({ type: "CLEAR_STREAMS", tabId: activeTab.id }, () => {
    renderStreams([]);
  });
});

portInput.addEventListener("change", async () => {
  const val = parseInt(portInput.value, 10);
  if (val >= 1024 && val <= 65535) {
    currentPort = val;
    try {
      await chrome.storage.local.set({ txcasterPort: val });
    } catch {}
    checkBridgeStatus();
  }
});

async function checkHostPermissions() {
  if (!chrome.permissions?.contains) return;
  try {
    const granted = await chrome.permissions.contains({ origins: ["<all_urls>"] });
    permBanner.classList.toggle("hidden", !!granted);
  } catch {
    // Ignore on browsers that auto-grant host_permissions
  }
}

grantPermBtn.addEventListener("click", async () => {
  try {
    const ok = await chrome.permissions.request({ origins: ["<all_urls>"] });
    if (ok) {
      permBanner.classList.add("hidden");
      showToast("Permission granted! Reload the video tab & press Play.");
    }
  } catch (err) {
    showToast(`Permission error: ${err.message}`, true);
  }
});

(async function init() {
  try {
    const saved = await chrome.storage.local.get("txcasterPort");
    if (saved?.txcasterPort) {
      currentPort = saved.txcasterPort;
      portInput.value = String(currentPort);
    }
  } catch {}

  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  activeTab = tab || null;

  await checkHostPermissions();
  await checkBridgeStatus();
  await refreshStreams();

  // Live-update popup whenever new streams are detected on the active tab
  if (chrome.storage?.onChanged) {
    chrome.storage.onChanged.addListener((changes, areaName) => {
      if (areaName === "session" && activeTab?.id && changes[`tab_${activeTab.id}`]) {
        renderStreams(changes[`tab_${activeTab.id}`].newValue || []);
      }
    });
  }
})();
