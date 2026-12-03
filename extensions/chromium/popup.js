// Popup: textContent only, no innerHTML, no eval. Storage and messaging
// are called in Promise form under Firefox and callback form under Chrome
// (see background.js) so the popup never hangs waiting for a callback
// that a Promise-style API never calls.
const api = typeof browser !== "undefined" ? browser : chrome;
const isFirefox = typeof browser !== "undefined";
const status = document.getElementById("status");
function getStorage(key) {
  if (isFirefox) return api.storage.local.get(key);
  return new Promise((resolve) => api.storage.local.get(key, resolve));
}
function setStorage(obj) {
  if (isFirefox) return api.storage.local.set(obj);
  return new Promise((resolve) => api.storage.local.set(obj, resolve));
}
function sendMessage(msg) {
  if (isFirefox) return api.runtime.sendMessage(msg);
  return new Promise((resolve) => api.runtime.sendMessage(msg, resolve));
}
async function refresh() {
  const s = await getStorage("token");
  const token = s.token;
  const fb = (await getStorage("lastFallback")).lastFallback;
  const note = document.getElementById("fallbackNote");
  if (note) note.textContent = fb ? "Last link fell back to browser download because FetchForge was not reachable." : "";
  status.textContent = token ? "Paired. Checking app…" : "Not paired yet. Use a pairing code from FetchForge, or Advanced for manual token. Native messaging is tried first.";
  try {
    const r = await sendMessage({ type: "checkBridge" });
    if (r && r.bridge) status.textContent = "FetchForge app is reachable on this machine.";
    else if (!token) status.textContent = "App not reachable. Install the desktop app, then save its bridge token above.";
  } catch (_) {
    if (!token) status.textContent = "App not reachable. Install the desktop app, then save its bridge token above.";
  }
}
document.getElementById("advancedToggle").onclick = () => {
  const d = document.getElementById("advanced");
  d.style.display = d.style.display === "none" ? "block" : "none";
};
document.getElementById("pair").onclick = async () => {
  const input = document.getElementById("pairCode");
  const r = await sendMessage({ type: "pairCode", code: input.value.trim() });
  input.value = "";
  status.textContent = r && r.ok ? "Paired with FetchForge." : "Pairing failed: " + (r && r.error ? r.error : "bridge not reachable");
  refresh();
};
document.getElementById("saveToken").onclick = async () => {
  const input = document.getElementById("token");
  await setStorage({ token: input.value.trim() });
  input.value = "";
  refresh();
};
document.getElementById("send").onclick = async () => {
  const url = document.getElementById("url").value.trim();
  const filename = document.getElementById("filename").value.trim() || undefined;
  const r = await sendMessage({ type: "sendUrl", url, filename });
  status.textContent = r && r.ok ? "Sent (or fell back to browser download)." : "Could not send. Is the link http/https?";
};
refresh();

// Media detection: list HLS / DASH streams seen on the active tab.
const MEDIA_PERMS = { permissions: ["webRequest"], origins: ["<all_urls>"] };
function requestMediaPerms() {
  if (isFirefox) return api.permissions.request(MEDIA_PERMS);
  return new Promise((resolve) => api.permissions.request(MEDIA_PERMS, resolve));
}
function removeMediaPerms() {
  if (isFirefox) return api.permissions.remove(MEDIA_PERMS);
  return new Promise((resolve) => api.permissions.remove(MEDIA_PERMS, resolve));
}
async function activeTab() {
  const q = { active: true, currentWindow: true };
  const tabs = isFirefox ? await api.tabs.query(q) : await new Promise((r) => api.tabs.query(q, r));
  return tabs && tabs[0];
}
async function showMedia() {
  const box = document.getElementById("media");
  const detect = document.getElementById("detect");
  box.textContent = "";
  const tab = await activeTab();
  if (!tab) return;
  const r = await sendMessage({ type: "listMedia", tabId: tab.id });
  detect.checked = !!(r && r.enabled);
  const media = (r && r.media) || [];
  if (detect.checked && media.length === 0) {
    const p = document.createElement("p");
    p.textContent = "No streams seen on this tab yet. Start the video, then reopen this popup.";
    box.appendChild(p);
  }
  for (const m of media.slice().reverse()) {
    const b = document.createElement("button");
    let label = m.url;
    try { const u = new URL(m.url); label = u.hostname + u.pathname.slice(-40); } catch (_) {}
    b.textContent = "Download " + m.kind + ": " + label;
    b.title = m.url;
    b.onclick = async () => {
      const res = await sendMessage({ type: "sendToApp", url: m.url });
      status.textContent = res && res.ok ? "Sent to FetchForge." : "FetchForge is not reachable.";
    };
    box.appendChild(b);
  }
}
document.getElementById("detect").onchange = async (e) => {
  // Permission prompts must come straight from the user's click.
  if (e.target.checked) {
    const ok = await requestMediaPerms();
    if (!ok) e.target.checked = false;
  } else {
    await removeMediaPerms();
  }
  showMedia();
};
document.getElementById("sendPage").onclick = async () => {
  const tab = await activeTab();
  if (!tab || !tab.url || !/^https?:\/\//i.test(tab.url)) {
    status.textContent = "This tab is not a web page FetchForge can open.";
    return;
  }
  const r = await sendMessage({ type: "sendToApp", url: tab.url });
  status.textContent = r && r.ok
    ? "Sent. The app uses yt-dlp for video pages; see the app if it reports that yt-dlp is missing."
    : "FetchForge is not reachable.";
};
showMedia();
