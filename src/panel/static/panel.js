// The panel: reads the API and draws it, again whenever the event stream
// says something changed. Every text that comes from the mesh (names,
// messages) goes in as text, never as HTML: anyone can name a node.
"use strict";

const API = "/api/v1";
const BROADCAST = 0xffffffff;
// The most a kind of change is drawn again: once per this many ms.
const REDRAW_MS = 1000;

const $ = (id) => document.getElementById(id);

function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === "style") node.style.cssText = value;
    else if (key in node) node[key] = value;
    else node.setAttribute(key, value);
  }
  for (const child of children.flat()) {
    if (child == null || child === false) continue;
    node.append(child instanceof Node ? child : String(child));
  }
  return node;
}

async function api(path) {
  const response = await fetch(API + path, { credentials: "same-origin" });
  // The token changed, or the cookie went: the page asks for it again.
  if (response.status === 401) {
    location.reload();
    throw new Error("unauthorized");
  }
  if (!response.ok) throw new Error(`${path}: ${response.status}`);
  return response.json();
}

// Do something through the API: the answer, or its error, said in the
// header. Returns whether it worked.
const REFUSALS = {
  radio_down: "the radio is not up",
  unknown_node: "the radio does not have that node",
  own_node: "the radio cannot forget itself",
  unknown_client: "no app remembered on that port",
  core_unavailable: "the splitter did not answer",
  database: "the database failed, see the log",
};

let saidTimer;
function said(text, tone = "") {
  $("said").textContent = text;
  $("said").className = `said ${tone}`;
  clearTimeout(saidTimer);
  saidTimer = setTimeout(() => ($("said").textContent = ""), 8000);
}

async function act(method, path, done) {
  try {
    const response = await fetch(API + path, { method, credentials: "same-origin" });
    if (response.status === 401) return location.reload(), false;
    const body = response.status === 204 ? {} : await response.json().catch(() => ({}));
    if (!response.ok) {
      said(`✗ ${REFUSALS[body.error] || body.error || response.status}`, "bad");
      return false;
    }
    said(`✓ ${typeof done === "function" ? done(body) : done}`, "ok");
    return true;
  } catch (e) {
    said(`✗ ${e.message}`, "bad");
    return false;
  }
}

// --- Time ---

const now = () => Math.floor(Date.now() / 1000);

function ago(unix) {
  if (!unix) return "never";
  const s = Math.max(0, now() - unix);
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}

function inSecs(unix) {
  const s = Math.max(0, unix - now());
  return s < 60 ? `in ${s}s` : `in ${Math.floor(s / 60)}m ${s % 60}s`;
}

// Hours and minutes, 24 h: 11:32.
const hm = (unix) => new Date(unix * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });

function clock(unix) {
  const d = new Date(unix * 1000);
  const today = new Date().toDateString() === d.toDateString();
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
  return today ? time : `${d.toLocaleDateString([], { day: "numeric", month: "short" })} ${time}`;
}

// --- Nodes, as meshctl draws them ---

const nodes = new Map();

// A node's colour, as meshctl gives it, as Meshtastic's apps do: its
// number's lower three bytes as red, green and blue, under black or white
// letters by how bright that is; the stylesheet keeps it within a lightness
// and chroma of its own for each theme.
function nodeStyle(num) {
  const [r, g, b] = [16, 8, 0].map((shift) => (num >>> shift) & 0xff);
  const bright = (r * 0.299 + g * 0.587 + b * 0.114) / 255 > 0.5;
  const hex = [r, g, b].map((c) => c.toString(16).padStart(2, "0")).join("");
  return `--node-bg: #${hex}; --node-fg: ${bright ? "#000000" : "#ffffff"}`;
}

// Two letters for a node with no short name: its words' first, or its
// first two; or the last four digits of its id.
function initials(name, num) {
  const words = (name || "").trim().split(/\s+/).filter(Boolean);
  if (!words.length) return num.toString(16).padStart(8, "0").slice(-4);
  const letters = words.length > 1 ? [...words[0]][0] + [...words[1]][0] : [...words[0]].slice(0, 2).join("");
  return letters.charAt(0).toUpperCase() + letters.slice(1);
}

function avatar(num, short, long) {
  const text = short || initials(long, num);
  const node = el("span", {
    className: `avatar${/[\p{L}\p{N}]/u.test(text) ? "" : " emoji"}`,
    title: `${long || hexId(num)} · click to see it`,
    style: nodeStyle(num),
  }, text);
  node.dataset.node = String(num >>> 0);
  return node;
}

const hexId = (num) => `!${(num >>> 0).toString(16).padStart(8, "0")}`;
// Text off the mesh may carry control characters a browser paints as
// nothing. The bell (alert) shows as one; the rest as their pictures.
const shown = (text) => text.replace(/[\x00-\x08\x0b-\x1f\x7f]/g,
  (c) => (c === "\x07" ? "🔔" : c === "\x7f" ? "\u2421" : String.fromCharCode(0x2400 + c.charCodeAt(0))));

function nodeLabel(num) {
  const node = nodes.get(num);
  return el("span", { className: "who" }, avatar(num, node?.short_name, node?.long_name), node?.long_name || hexId(num));
}

// --- Sections ---

const TABS = ["status", "radio", "nodes", "traffic", "chat", "splitter"];
let current = "status";
// Whether the conversation open is read at its end, so that it opens there
// and follows what comes. Only scrolling it while it is shown changes it: a
// hidden pane has no height to measure, nor to scroll to the end of.
let chatAtEnd = true;

// The keys each section answers to, said at the foot of the page.
const KEYS = {
  status: [["1–6", "sections"], ["o", "our node's own packets"], ["?", "settings & keys"]],
  radio: [["1–6", "sections"], ["[ ]", "previous · next part"], ["/", "find a setting"], ["q", "share"], ["r t b x", "commands"], ["?", "settings & keys"]],
  nodes: [["1–6", "sections"], ["/", "find"], ["j k", "move"], ["o", "order by"], ["enter", "all of it"], ["q", "share"], ["?", "settings & keys"]],
  traffic: [["1–6", "sections"], ["/", "a node's"], ["j k", "move"], ["enter", "open it"], ["o", "ours"], ["p", "pause"], ["?", "settings & keys"]],
  chat: [["1–6", "sections"], ["/", "find"], ["j k", "previous · next"], ["?", "settings & keys"]],
  splitter: [["1–6", "sections"], ["/", "find"], ["p", "pause"], ["?", "settings & keys"]],
};

function show(tab) {
  if (!TABS.includes(tab)) tab = "status";
  current = tab;
  for (const button of document.querySelectorAll("[data-tab]")) {
    button.setAttribute("aria-selected", String(button.dataset.tab === tab));
  }
  for (const section of document.querySelectorAll("main > section")) section.hidden = section.id !== tab;
  if (tab === "chat" && chatAtEnd) $("chat-lines").scrollTop = $("chat-lines").scrollHeight;
  if (location.hash !== `#${tab}`) history.replaceState(null, "", `#${tab}`);
  $("keys").replaceChildren(el("div", { className: "keys" }, ...KEYS[tab].map(([key, what]) => el("span", {}, el("kbd", {}, key), ` ${what}`))),
    el("button", { type: "button", className: "version", title: "About", onclick: () => openSettings("about") }, VERSION));
  document.body.classList.remove("scrolled");
  $("where").textContent = `/ ${document.querySelector(`[data-tab="${tab}"] .short`).textContent}`;
  $("main").scrollTop = 0;
  footReached = false;
  if (tab === "status") drawStatus();
  placeFoot();
}

const VERSION = `tasticsplitter ${$("version-said").textContent}`;

for (const button of document.querySelectorAll("[data-tab]")) {
  button.addEventListener("click", () => (show(button.dataset.tab), refreshShown()));
}
document.addEventListener("keydown", (e) => {
  // Esc in a box empties it, and then leaves it.
  if (e.key === "Escape" && e.target.matches("input[type=search], input[type=text]") && !e.target.closest("dialog")) {
    if (e.target.value) {
      e.target.value = "";
      e.target.dispatchEvent(new Event("input"));
    } else e.target.blur();
    return;
  }
  // In chat, as in meshctl's fake: alt and the arrows open the one before
  // or after, from anywhere but a window.
  if (current === "chat" && !e.target.closest("dialog")) {
    if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
      e.preventDefault();
      $("chat-find").blur();
      return stepChat(e.key === "ArrowDown" ? 1 : -1);
    }
  }
  if (e.ctrlKey || e.metaKey || e.altKey || e.target.closest("input, textarea, select, dialog")) return;
  if (e.key === "," || e.key === "?") {
    e.preventDefault();
    openSettings();
    return;
  }
  if (current === "status" && e.key === "o") {
    $("st-ours").click();
    return;
  }
  if (current === "nodes") {
    if (e.key === "/") {
      e.preventDefault();
      $("nodes-filter").focus();
      return;
    }
    if (e.key === "j" || e.key === "ArrowDown") return e.preventDefault(), stepNode(1);
    if (e.key === "k" || e.key === "ArrowUp") return e.preventDefault(), stepNode(-1);
    if (e.key === "o") return orderBy(ORDERS[(ORDERS.indexOf(sort.key) + 1) % ORDERS.length]);
    if (chosen != null && nodes.has(chosen)) {
      // Not let through: the same Enter would press the dialog's close.
      if (e.key === "Enter") return e.preventDefault(), showNode(chosen);
      if (e.key === "c" && messages.some((m) => chatOf(m).id === `dm${chosen}`)) return chatWith(chosen);
      if (e.key === "l") return packetsOf(chosen);
      if (e.key === "Delete") return forgetNode(chosen);
      if (e.key === "q" && nodes.get(chosen)?.shareable) return openContact(chosen);
    }
  }
  if (current === "splitter") {
    if (e.key === "/") {
      e.preventDefault();
      $("a-find").focus();
      return;
    }
    if (e.key === "p") return $("a-live").click();
  }
  if (current === "chat") {
    if (e.key === "/") {
      e.preventDefault();
      $("chat-find").focus();
      return;
    }
    // The arrows alone scroll the conversation.
    if (e.key === "j") return stepChat(1);
    if (e.key === "k") return stepChat(-1);
  }
  if (current === "traffic") {
    if (e.key === "/") {
      e.preventDefault();
      $("f-node").focus();
      return;
    }
    if (e.key === "j" || e.key === "ArrowDown") return e.preventDefault(), stepPacket(1);
    if (e.key === "k" || e.key === "ArrowUp") return e.preventDefault(), stepPacket(-1);
    if (e.key === "p") return $("f-live").click();
    if (e.key === "o") return $("f-ours").click();
    if (e.key === "Enter" && chosenSeq != null) return e.preventDefault(), showPacket(chosenSeq);
  }
  if (current === "radio") {
    if (e.key === "/") {
      e.preventDefault();
      $("radio-find").focus();
      return;
    }
    if (e.key === "[" || e.key === "]") return stepPart(e.key === "]" ? 1 : -1);
    if (e.key === "q") return openContact();
    const command = { r: "resync", t: "time", b: "reboot", x: "reset-nodes" }[e.key];
    if (command) return document.querySelector(`#radio [data-do="${command}"]`).click();
  }
  const tab = TABS[Number(e.key) - 1];
  if (tab && e.key !== "0") show(tab), refreshShown();
});

// On a phone the foot comes up near the end of the page and stays there while
// lines arrive, so they never push it from under a finger; going back up puts
// it away. A page too short to scroll has it from the start.
let footReached = false, settleUntil = 0, settleFrom = 0;
function placeFoot(up) {
  const main = $("main"), left = main.scrollHeight - main.clientHeight - main.scrollTop;
  if (main.scrollTop > 0 && left < 160) footReached = true;
  else if (up) footReached = false;
  const shown = footReached || main.scrollHeight <= main.clientHeight + 160;
  if (shown !== document.body.classList.contains("foot")) settle();
  document.body.classList.toggle("foot", shown);
}
function settle() {
  settleUntil = performance.now() + 300;
  settleFrom = $("main").scrollTop;
}
const growing = new ResizeObserver(() => placeFoot(false));
for (const section of document.querySelectorAll("main > section")) growing.observe(section);

// On a phone the tabs go away while reading down, and come back going up.
// While they or the foot slide, the page moves under the reader: what the
// scroll does then is the layout's, not theirs.
let lastScroll = 0, lastEnd = 0;
$("main").addEventListener("scroll", () => {
  const main = $("main"), top = main.scrollTop, end = main.scrollHeight - main.clientHeight;
  // The page grew or shrank under the reader: the browser kept their place.
  const clamped = end !== lastEnd;
  lastEnd = end;
  if (clamped || performance.now() < settleUntil) {
    // The layout moves the page less than a tab bar or a foot; a reader
    // going up moves it more.
    placeFoot(!clamped && settleFrom - top > 60);
    lastScroll = top;
    // At the top of the page the tabs are always there.
    if (top <= 48) document.body.classList.remove("scrolled");
    return;
  }
  if (Math.abs(top - lastScroll) < 8) return placeFoot(false);
  const down = top > lastScroll;
  lastScroll = top;
  placeFoot(!down);
  const hide = down && top > 48;
  if (hide !== document.body.classList.contains("scrolled")) settle();
  document.body.classList.toggle("scrolled", hide);
}, { passive: true });

// --- Settings: this browser's, the keys, the API ---

function openSettings(part) {
  for (const block of document.querySelectorAll(".keyblock")) block.classList.toggle("here", block.dataset.for === current);
  if (!$("settings").open) $("settings").showModal();
  if (part) $(part).scrollIntoView({ block: "start" });
}
$("settings-open").addEventListener("click", () => openSettings());
$("settings-close").addEventListener("click", () => $("settings").close());
$("settings").addEventListener("click", (e) => e.target === $("settings") && $("settings").close());

// The theme: the system's, light or dark, kept in this browser.
function setTheme(theme) {
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  for (const input of document.querySelectorAll('#theme-choice input')) input.checked = input.value === theme;
  try {
    if (theme === "auto") localStorage.removeItem("tasticsplitter.theme");
    else localStorage.setItem("tasticsplitter.theme", theme);
  } catch {}
}
for (const input of document.querySelectorAll('#theme-choice input')) {
  input.addEventListener("change", () => input.checked && setTheme(input.value));
}
setTheme(document.documentElement.dataset.theme || "auto");

// --- Radio ---

// Each state as the bar says it, and shorter for a phone's.
const STATES = {
  up: ["● up", "ok", "● up"],
  syncing: ["◐ reading its configuration", "warn", "◐ reading"],
  connecting: ["◌ connecting", "warn", "◌ connecting"],
  waiting: ["○ waiting to retry", "bad", "○ retrying"],
};

function tile(key, value, sub, big = false) {
  return el("div", { className: "tile" },
    el("div", { className: "k" }, key),
    el("div", { className: `v${big ? " big" : ""}` }, value),
    sub ? el("div", { className: "sub" }, sub) : null);
}

let radio = null;

async function loadRadio() {
  radio = await api("/radio");
  const [label, tone, short] = STATES[radio.state] || [radio.state, "", radio.state];
  const up = radio.state === "up" && radio.up_since ? ` ${since(radio.up_since)}` : "";
  $("radio-tag").replaceChildren(el("span", { className: "long" }, label + up), el("span", { className: "short" }, short + up));
  $("radio-tag").title = label + up;
  $("radio-tag").className = tone;
  const node = radio.node;
  $("node-avatar").replaceChildren(node ? avatar(node.num, node.short_name, node.long_name) : "");
  $("node-name").textContent = node?.long_name || "…";
  $("node-id").textContent = node?.id || "";
  if (node?.long_name) document.title = `${node.long_name} · tasticsplitter`;
  if (current === "chat") drawChats();

  drawRadio();
}

// A setting as read from the radio, if read yet.
function setting(section, name) {
  return config?.sections?.find((s) => s.id === section)?.fields.find((f) => f.name === name);
}
const val = (section, name) => setting(section, name)?.value;
const leaves = (fields) => fields.flatMap((f) => (f.fields.length ? leaves(f.fields) : [f]));

// Words said one after the other, the empty ones left out.
function joined(...parts) {
  return parts.filter((p) => p != null && p !== false && p !== "").flatMap((p, i) => (i ? [" · ", ...[p].flat()] : [p].flat()));
}

// --- Radio: on one side what matters of it at a glance, in places that
// stay put; on the other its configuration, by subject, one part at a time.

// The parts, in order, and what of the configuration each takes, in the
// order shown: what is touched most goes first. What no part names goes to
// "other"; modules not named, to "modules".
const PARTS = [
  { id: "lora", title: "lora", parts: ["config.lora"] },
  { id: "channels", title: "channels", parts: (id) => id.startsWith("channel.") },
  { id: "network", title: "network", parts: ["config.network", "module.mqtt", "config.bluetooth"] },
  { id: "device", title: "device", parts: ["config.device", "config.power", "config.position", "config.security",
    "owner", "my_info", "metadata", "config.display", "config.device_ui"] },
  { id: "modules", title: "modules", parts: (id) => id.startsWith("module.") },
  { id: "other", title: "other", parts: () => true },
];

const lastOf = (list) => list?.[list.length - 1];

// The gist of each part, said on top of it.
const GISTS = {
  lora: () => joined(radio.region, radio.preset || (radio.region ? "custom" : ""),
    setting("config.lora", "hop_limit") && `hop limit ${val("config.lora", "hop_limit")}`,
    val("config.lora", "tx_enabled") === false && el("span", { className: "bad" }, "transmit off")),
  channels: () => {
    const channels = radio.channels || [];
    const open = channels.filter((c) => ["default", "simple", "none"].includes(c.encryption)).length;
    const mqtt = channels.filter((c) => c.uplink || c.downlink).length;
    return joined(channels.length === 1 ? "1 channel" : `${channels.length} channels`, open && el("span", { className: "warn" }, `${open} anybody reads`), mqtt && `mqtt on ${mqtt}`);
  },
  device: () => {
    const gps = val("config.position", "gps_mode");
    const admins = val("config.security", "admin_key");
    const n = Array.isArray(admins) ? admins.filter(Boolean).length : 0;
    return joined(radio.node?.hw_model, val("config.device", "role"), radio.node?.firmware && `fw ${radio.node.firmware}`,
      setting("my_info", "reboot_count")?.set && `${val("my_info", "reboot_count")} reboots`,
      val("config.power", "is_power_saving") && "power saving",
      gps === "ENABLED" ? "GPS on" : gps === "NOT_PRESENT" ? "no GPS" : gps ? "GPS off" : "",
      val("config.position", "fixed_position") && "fixed position",
      n && (n === 1 ? "1 admin key" : `${n} admin keys`), val("config.security", "is_managed") && "managed",
      val("config.security", "admin_channel_enabled") && el("span", { className: "warn" }, "admin channel on"));
  },
  network: () => joined(val("config.network", "wifi_enabled") ? `wifi on${val("config.network", "wifi_ssid") ? ` · ${val("config.network", "wifi_ssid")}` : ""}` : "wifi off",
    val("config.network", "eth_enabled") && "ethernet on",
    val("config.bluetooth", "enabled") ? `bluetooth on · ${String(val("config.bluetooth", "mode") ?? "").toLowerCase().replace(/_/g, " ")}` : "bluetooth off",
    val("module.mqtt", "enabled")
      ? [el("span", { className: "ok" }, "mqtt on"), val("module.mqtt", "address") ? ` · ${val("module.mqtt", "address")}` : "",
        val("module.mqtt", "encryption_enabled") ? " · encrypted" : "", val("module.mqtt", "tls_enabled") ? " · tls" : "",
        val("module.mqtt", "map_reporting_enabled") ? " · on the map" : ""]
      : "mqtt off"),
  modules: (sections) => {
    const set = sections.filter((s) => leaves(s.fields).some((f) => f.set));
    return joined(set.length ? `set: ${set.map((s) => s.title.toLowerCase()).join(", ")}` : "", sections.length - set.length && `${sections.length - set.length} as they come`);
  },
};

function setSaid(sections) {
  const n = sections.reduce((k, s) => k + leaves(s.fields).filter((f) => f.set).length, 0);
  return [n ? (n === 1 ? "1 setting set" : `${n} settings set`) : "all as they come"];
}

// A node as a contact, the radio's own when none is given: its QR code and
// link, over the page.
const QR_ICON = `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="4" width="6" height="6" rx="1"/><rect x="14" y="4" width="6" height="6" rx="1"/><rect x="4" y="14" width="6" height="6" rx="1"/><path d="M14 14h2v2h-2zM18 18h2v2h-2zM14 20v-2M20 14v2"/></svg>`;

async function openContact(num = null) {
  const known = num == null ? null : nodes.get(num);
  $("contact-title").textContent = num == null ? "share this node" : `share ${known?.long_name || hexId(num)}`;
  $("contact-qr").replaceChildren(el("p", { className: "faint" }, "…"));
  $("contact-url").textContent = "";
  $("contact-copy").hidden = true;
  if (!$("contact-dialog").open) $("contact-dialog").showModal();
  try {
    const contact = await api(num == null ? "/radio/contact" : `/nodes/${hexId(num)}/contact`);
    $("contact-qr").innerHTML = contact.svg;
    $("contact-url").textContent = contact.url;
    $("contact-copy").hidden = false;
  } catch {
    $("contact-qr").replaceChildren(el("p", { className: "faint" }, num == null
      ? "not yet: the radio has not said who it is, or has no public key"
      : "the radio has no public key of it: the apps refuse a contact without one"));
  }
}

// In a node's window, where no other opens over it: its contact link to
// copy, as the apps read it.
function shareLine(num) {
  const url = el("code", { className: "clip" }, "…");
  const copy = el("button", { type: "button", disabled: true }, "copy");
  api(`/nodes/${hexId(num)}/contact`).then((c) => {
    url.textContent = c.url;
    url.title = c.url;
    copy.disabled = false;
  }, () => (url.textContent = "no contact: the radio has no public key of it"));
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(url.textContent);
      copy.textContent = "copied";
    } catch {
      getSelection().selectAllChildren(url);
      copy.textContent = "selected";
    }
    setTimeout(() => (copy.textContent = "copy"), 2000);
  });
  return el("div", { className: "share-line" }, el("span", { className: "dim" }, "contact"), url, copy);
}

$("contact-close").addEventListener("click", () => $("contact-dialog").close());
$("contact-dialog").addEventListener("click", (e) => e.target === $("contact-dialog") && $("contact-dialog").close());
$("contact-copy").addEventListener("click", async () => {
  const url = $("contact-url").textContent;
  try {
    await navigator.clipboard.writeText(url);
    $("contact-copy").textContent = "copied";
  } catch {
    // Away from https or localhost the browser keeps the clipboard: the
    // link is selected instead, to copy by hand.
    getSelection().selectAllChildren($("contact-url"));
    $("contact-copy").textContent = "selected";
  }
  setTimeout(() => ($("contact-copy").textContent = "copy"), 2000);
});

// A big figure and what it is, as on the status page.
const figure = (v, k) => el("div", {}, el("div", { className: "big" }, v), el("div", { className: "dim" }, k));

// Parts that went into another one keep their place.
const MERGED = { user: "lora", node: "device", power: "device", position: "device", security: "device", display: "device", mqtt: "network" };
let radioPart = localStorage.getItem("tasticsplitter.radio-part") || "lora";
radioPart = MERGED[radioPart] || radioPart;

function drawRadio() {
  if (!radio) return;
  const node = radio.node;
  const [label, tone] = STATES[radio.state] || [radio.state, ""];
  const ls = health?.local_stats ?? [];
  const dev = health?.device ?? [];

  $("rd-who").replaceChildren(
    node ? avatar(node.num, node.short_name, node.long_name) : "",
    el("div", {}, el("div", { className: "name" }, node?.long_name || "not known yet"),
      el("div", { className: "dim" }, node ? `${node.id} · ${node.num >>> 0}` : "")),
    node ? el("button", { type: "button", className: "share", title: "Share this node: its QR code (q)",
      "aria-label": "Share this node", innerHTML: QR_ICON, onclick: () => openContact() }) : "");
  const reboots = setting("my_info", "reboot_count");
  const hops = setting("config.lora", "hop_limit");
  $("rd-node").replaceChildren(...kv([
    ["hardware", node ? joined(node.hw_model || "unknown", val("config.device", "role") ?? nodeList.find((n) => n.local)?.role) : "—"],
    ["firmware", node?.firmware ? joined(node.firmware, reboots?.set && el("span", { className: "dim" }, `${reboots.value} reboots`)) : "—"],
    val("owner", "is_licensed") || val("owner", "is_unmessagable")
      ? ["user", joined(val("owner", "is_licensed") && el("span", { className: "warn" }, "licensed: no encryption"),
        val("owner", "is_unmessagable") && "unmessagable")] : null,
    ["link", [el("span", { className: tone }, label), radio.up_since ? ` since ${hm(radio.up_since)}` : "",
      el("span", { className: "dim" }, ` · ${radio.backend}`),
      radio.losses ? el("span", { className: "warn" }, ` · ${radio.losses === 1 ? "lost once" : `lost ${radio.losses} times`}`) : ""]],
    ["clock", radioClock()],
    radio.state === "waiting" ? ["why", el("span", { className: "bad" }, radio.last_error || "—")] : null,
    radio.state === "waiting" && radio.next_attempt ? ["next try", inSecs(radio.next_attempt)] : null,
    ["lora", joined(radio.region, radio.preset || (radio.region ? "custom" : ""), hops && `hop ${hops.value}`)],
    ["node db", `${radio.nodes} nodes`],
  ]));

  // Power: the last said, and the battery's line.
  const d = lastOf(dev);
  const uptime = (d ?? lastOf(ls))?.uptime;
  $("rd-power").replaceChildren(
    figure(d?.battery == null ? "—" : d.battery > 100 ? "ext" : `${d.battery} %`, d?.battery > 100 ? "external power" : "battery"),
    figure(d?.voltage ? `${d.voltage.toFixed(2)} V` : "—", "voltage"),
    figure(uptime != null ? duration(uptime).replace(/ \d+s$/, "") : "—", "uptime"));
  const bars = dev.filter((s) => s.battery != null && s.battery <= 100);
  const batteryOpts = { unit: " %", digits: 0, max: 100, low: true, W: chartWidth("rd-battery") };
  const batteryPoints = bars.map((s) => ({ at: s.at, v: s.battery }));
  $("rd-battery").replaceChildren(dayHas("battery")
    ? dayBars("battery", batteryPoints, batteryOpts)
    : bars.length
    ? hourBars(batteryPoints, batteryOpts)
    : el("p", { className: "faint" }, d?.battery > 100 ? "on external power, no battery to chart" : "not said yet: the radio says it every few minutes"));

  // Air: how busy the channel is, what it sends, and the queue.
  const util = (dev.length ? dev : ls).filter((s) => s.channel_utilization != null);
  const air = lastOf(util);
  const q = radio.queue;
  $("rd-air").replaceChildren(
    figure(air ? `${air.channel_utilization.toFixed(1)} %` : "—", "channel use"),
    figure(air ? `${(air.air_util_tx ?? 0).toFixed(2)} %` : "—", "air tx"),
    figure(q.max ? `${q.free}/${q.max}` : "—", "tx queue"));
  const utilPoints = util.map((s) => ({ at: s.at, v: s.channel_utilization }));
  $("rd-util").replaceChildren(dayHas("util")
    ? dayBars("util", utilPoints, { unit: " %", W: chartWidth("rd-util") })
    : util.length
    ? hourBars(utilPoints, { unit: " %", W: chartWidth("rd-util") })
    : el("p", { className: "faint" }, "the radio has not reported it yet"));

  // Channels, each in a line.
  const counted = new Map((stats?.channels || []).map((c) => [c.channel, c]));
  $("rd-channels").replaceChildren(...((radio.channels || []).length ? radio.channels.map((c) => {
    const [enc, etone] = ENCRYPTIONS[c.encryption] || [c.encryption, ""];
    const mqtt = c.uplink || c.downlink ? ` · mqtt ${c.uplink ? "↑" : ""}${c.downlink ? "↓" : ""}` : "";
    const count = counted.get(c.index);
    return line(el("span", { className: "faint n" }, String(c.index)), el("span", { className: "name", title: c.name }, c.name),
      el("span", { className: etone === "ok" ? "dim" : etone, title: `${enc}\n${count?.heard ?? 0} heard · ${count?.sent ?? 0} sent since the splitter started` },
        `${c.encryption === "key" ? "own key" : c.encryption === "default" ? "default key" : enc}${mqtt}`));
  }) : [el("p", { className: "faint" }, "not known yet")]));

  drawParts();
  drawChannels();
  drawStatus();
}

// The configuration: the part chosen, or what a search finds in them all.
function drawParts() {
  const find = $("radio-find").value.trim().toLowerCase();
  const unset = $("radio-unset").checked || !!find;
  const taken = new Map(PARTS.map((p) => [p.id, []]));
  for (const section of config?.sections || []) {
    const part = PARTS.find((p) => (Array.isArray(p.parts) ? p.parts.includes(section.id) : p.parts(section.id)));
    taken.get(part.id).push(section);
  }
  for (const p of PARTS) if (Array.isArray(p.parts)) taken.get(p.id).sort((a, b) => p.parts.indexOf(a.id) - p.parts.indexOf(b.id));
  const present = PARTS.filter((p) => taken.get(p.id).length);
  if (present.length && !present.some((p) => p.id === radioPart)) radioPart = present[0].id;
  $("rd-tabs").replaceChildren(...present.map((p) => {
    const b = el("button", { type: "button", onclick: () => choosePart(p.id) }, p.title);
    b.setAttribute("aria-current", String(!find && p.id === radioPart));
    return b;
  }));
  const card = (s, rows, part) => {
    const title = [part ? `${part.title} · ` : "", s.title, el("span", { className: "faint" }, ` ${s.id}`)];
    return el("div", { className: "card", "data-section": s.id },
      el("h4", {}, part ? el("button", { type: "button", className: "open", title: `Open ${part.title}, all of it`,
        onclick: () => openSection(part.id, s.id) }, ...title) : title), rows);
  };
  if (find) {
    // A section found by its name comes whole; else only what matches.
    const named = (s) => `${s.title} ${s.id} ${s.id.startsWith("channel.") ? radio?.channels?.find((c) => `channel.${c.index}` === s.id)?.name ?? "" : ""}`
      .toLowerCase().includes(find);
    const found = present.flatMap((p) => taken.get(p.id).map((s) => {
      if (!named(s)) return { p, s, rows: fieldRows(s.fields, { unset, find }) };
      const rows = fieldRows(s.fields, { unset: $("radio-unset").checked });
      return { p, s, rows: rows.length ? rows : fieldRows(s.fields) };
    })).filter((x) => x.rows.length);
    const parts = new Set(found.map((x) => x.p.id)).size;
    $("rd-gist").replaceChildren(found.length
      ? `found in ${found.length === 1 ? "1 section" : `${found.length} sections`}${parts > 1 ? ` of ${parts} parts` : ""} · a title opens its part`
      : "nothing matches");
    $("rd-settings").replaceChildren(...stacks(found.map(({ rows }) => rows.length), found.map(({ p, s, rows }) => card(s, rows, p))));
    return;
  }
  const sections = taken.get(radioPart) || [];
  $("rd-gist").replaceChildren(...(config ? (GISTS[radioPart]?.(sections) ?? []).concat() : [el("span", { className: "faint" }, "not read yet")]));
  if (config && !$("rd-gist").childNodes.length) $("rd-gist").replaceChildren(...setSaid(sections));
  const cards = sections.map((s) => ({ s, rows: fieldRows(s.fields, { unset }) }));
  const shown = cards.filter((c) => c.rows.length);
  const hidden = cards.length - shown.length;
  $("rd-settings").replaceChildren(...stacks(shown.map(({ rows }) => rows.length), shown.map(({ s, rows }) => card(s, rows))),
    ...(hidden && !unset ? [el("p", { className: "faint" }, `${hidden === 1 ? "1 more" : `${hidden} more`} left as they come: `,
      cards.filter((c) => !c.rows.length).map((c) => c.s.title).join(", "))] : []));
  if (config && !shown.length && !hidden) $("rd-settings").replaceChildren(el("p", { className: "faint" }, "all left as they come"));
}

// The cards in two stacks, in order: the first ones on the left, as many as
// leave the two the least apart, by rows; on a tie the left takes more. Said
// by the rows, not the drawn heights, so a card never moves from one side to
// the other as the page draws again.
function stacks(rows, drawn) {
  if (!drawn.length) return [];
  const weights = rows.map((n) => n + 1);
  const all = weights.reduce((a, b) => a + b, 0);
  let left = 0, best = 0, gap = Infinity;
  for (let k = 1; k <= weights.length; k++) {
    left += weights[k - 1];
    const d = Math.abs(all - 2 * left);
    if (d <= gap) (gap = d), (best = k);
    else break;
  }
  return [el("div", { className: "stacks" },
    el("div", { className: "stack" }, ...drawn.slice(0, best)), el("div", { className: "stack" }, ...drawn.slice(best)))];
}

// From a search, to the part a section is in, with that section in sight.
function openSection(part, section) {
  choosePart(part);
  const at = document.querySelector(`#rd-settings [data-section="${CSS.escape(section)}"]`);
  if (!at) return;
  at.scrollIntoView({ block: "start" });
  at.classList.remove("found");
  void at.offsetWidth;
  at.classList.add("found");
}

function choosePart(id) {
  radioPart = id;
  localStorage.setItem("tasticsplitter.radio-part", id);
  if ($("radio-find").value) $("radio-find").value = "";
  drawParts();
}

function stepPart(by) {
  const ids = [...$("rd-tabs").children].map((b) => b.textContent);
  const parts = PARTS.filter((p) => ids.includes(p.title)).map((p) => p.id);
  if (!parts.length) return;
  const at = parts.indexOf(radioPart);
  choosePart(parts[(at + by + parts.length) % parts.length]);
}

$("radio-find").addEventListener("input", drawParts);
$("radio-unset").addEventListener("change", drawParts);

// How long since: 2h 14m.
function since(unix) {
  return duration(Math.max(0, now() - unix)).replace(/ \d+s$/, "");
}

const ENCRYPTIONS = {
  none: ["none", "bad"],
  default: ["the default key: anybody reads it", "warn"],
  simple: ["a well known key", "warn"],
  key: ["a key of its own", "ok"],
};

function channelName(index) {
  return radio?.channels?.find((c) => c.index === index)?.name ?? `#${index}`;
}

function drawChannels() {
  const channels = radio?.channels || [];
  const counted = new Map((stats?.channels || []).map((c) => [c.channel, c]));
  // The log's channel filter follows them.
  const pick = $("f-channel");
  const chosen = pick.value;
  pick.replaceChildren(el("option", { value: "" }, "any"),
    ...channels.map((c) => el("option", { value: String(c.index) }, `${c.index} ${c.name}`)));
  pick.value = chosen;
}

// --- Charts: plain SVG, one axis, the value said on hover ---

// Every chart is drawn at the width its box has, one SVG unit a pixel, so
// its labels are the same size wherever it is; a box not shown yet gets a
// guess, and the chart is drawn again when it is.
const chartWidth = (id) => Math.round($(id).clientWidth) || 300;

const SVG = "http://www.w3.org/2000/svg";
function svg(tag, attrs = {}, ...children) {
  const node = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  for (const child of children) if (child) node.append(child);
  return node;
}
const tip = (text) => svg("title", {}, document.createTextNode(text));

// Stacked bars of heard and sent, one per bucket.
// One series only (single), the tip says just the count.
function columns(buckets, label, { W = 720, H = 140, every = 3, single = false } = {}) {
  const B = 18;
  const max = Math.max(1, ...buckets.map((b) => b.heard + b.sent));
  const w = W / buckets.length;
  const chart = svg("svg", { viewBox: `0 0 ${W} ${H + B}`, class: "columns", role: "img" },
    svg("line", { x1: 0, x2: W, y1: H, y2: H, class: "axis" }));
  buckets.forEach((b, i) => {
    const hh = (b.heard / max) * (H - 4), hs = (b.sent / max) * (H - 4);
    const x = i * w + 1, bw = Math.max(1, w - 2);
    const g = svg("g", {}, tip(single ? `${label(b)} · ${b.heard}` : `${label(b)} · ${b.heard} heard · ${b.sent} sent`));
    if (hh) g.append(svg("rect", { x, y: H - hh, width: bw, height: hh, rx: 2, class: "s1" }));
    if (hs) g.append(svg("rect", { x, y: H - hh - hs - (hh ? 2 : 0), width: bw, height: hs, rx: 2, class: "s2" }));
    g.append(svg("rect", { x: i * w, y: 0, width: w, height: H, class: "hit" }));
    chart.append(g);
    if (i % every === 0) {
      const t = svg("text", { x: i ? x + bw / 2 : 0, y: H + 13, class: "tick", "text-anchor": i ? "middle" : "start" });
      t.textContent = label(b);
      chart.append(t);
    }
  });
  return chart;
}

// One bar per hour of the last 24, the hour's average; hours with no
// report are left empty.
// A fixed max keeps a scale (battery: 0 to 100); low says the lowest, not
// the peak, for measures where going down is the news.
function hourBars(points, { unit = "", digits = 1, max: top, low = false, W = 300, H = 48, every = 6 } = {}) {
  const B = 18, HOUR = 3_600_000;
  const end = Math.ceil(Date.now() / HOUR) * HOUR;
  const hours = Array.from({ length: 24 }, (_, i) => ({ start: end - (24 - i) * HOUR, sum: 0, n: 0 }));
  for (const p of points) {
    const i = Math.floor((p.at - (end - 24 * HOUR)) / HOUR);
    if (i >= 0 && i < 24) (hours[i].sum += p.v), hours[i].n++;
  }
  const max = top ?? Math.max(1, ...hours.map((h) => (h.n ? h.sum / h.n : 0)));
  const w = W / hours.length;
  const chart = svg("svg", { viewBox: `0 0 ${W} ${H + B}`, class: "columns", role: "img" },
    svg("line", { x1: 0, x2: W, y1: H, y2: H, class: "axis" }));
  const label = (h) => new Date(h.start).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  hours.forEach((h, i) => {
    const x = i * w + 1, bw = Math.max(1, w - 2);
    const avg = h.n ? h.sum / h.n : null;
    const g = svg("g", {}, tip(`${label(h)} · ${avg == null ? "no report" : `${avg.toFixed(digits)}${unit}, ${h.n} report${h.n === 1 ? "" : "s"}`}`));
    if (avg) {
      const bh = Math.max(1, (avg / max) * (H - 4));
      g.append(svg("rect", { x, y: H - bh, width: bw, height: bh, rx: 1, class: "s1" }));
    }
    g.append(svg("rect", { x: i * w, y: 0, width: w, height: H, class: "hit" }));
    chart.append(g);
    if (i % every === 0) {
      const t = svg("text", { x: i ? x + bw / 2 : 0, y: H + 13, class: "tick", "text-anchor": i ? "middle" : "start" });
      t.textContent = label(h);
      chart.append(t);
    }
  });
  const last = points[points.length - 1];
  const values = points.map((p) => p.v);
  const edge = low ? `low ${Math.min(...values).toFixed(digits)}` : `peak ${Math.max(...values).toFixed(digits)}`;
  return el("div", {}, chart, el("p", { className: "dim chart-note" },
    `now ${last.v.toFixed(digits)}${unit} · ${edge}${unit}`));
}

function legend() {
  return el("div", { className: "legend" },
    el("span", {}, el("i", { className: "s1" }), "heard"),
    el("span", {}, el("i", { className: "s2" }), "sent"));
}

// --- History: the figures the database keeps, an hour a row ---

const HOUR = 3600, DAY = 86_400;
// Seconds east of UTC, so days start at local midnight.
const tzOffset = () => -new Date().getTimezoneOffset() * 60;
// The starts of `count` steps of `step` seconds, the last the one now is in.
function stepStarts(step, count) {
  const off = tzOffset(), now = Math.floor(Date.now() / 1000);
  const end = Math.floor((now + off) / step) * step - off + step;
  return Array.from({ length: count }, (_, i) => end - (count - i) * step);
}
const readHistory = (since, step) => api(`/stats/history?since=${since}&step=${step}&offset=${tzOffset()}`);

// The last day, hour by hour, for the cards: read again a minute later at
// the soonest.
let day = null, dayRead = 0;
async function loadDay() {
  if (Date.now() - dayRead < 60_000) return;
  dayRead = Date.now();
  try {
    const starts = stepStarts(HOUR, 24);
    day = { starts, ...(await readHistory(starts[0], HOUR)) };
  } catch (e) {
    console.warn(e);
  }
}

// How a step is named: under its bar, and when hovered.
function stepNames(step, span) {
  const at = (t, o) => new Date(t * 1000).toLocaleString([], o);
  const HM = { hour: "2-digit", minute: "2-digit", hourCycle: "h23" };
  const tick = span <= DAY ? (t) => at(t, HM)
    : span <= 120 * DAY ? (t) => at(t, { day: "numeric", month: "short" })
    : (t) => at(t, { month: "short" });
  // Months say their year on the first label and in January.
  const label = span <= 120 * DAY ? (t) => tick(t)
    : (t, first) => (first || new Date(t * 1000).getMonth() === 0 ? at(t, { month: "short", year: "numeric" }) : tick(t));
  const date = (t) => at(t, { weekday: "short", day: "numeric", month: "short" });
  const tip = step < DAY ? (t) => `${date(t)} ${at(t, HM)}–${at(t + step, HM)}`
    : step === DAY ? date
    : (t) => `${at(t, { day: "numeric", month: "short" })} – ${at(Math.min(t + step - DAY, Date.now() / 1000), { day: "numeric", month: "short", year: "numeric" })}`;
  return { tick, label, tip };
}

// Bars, one per step: heard and sent stacked (traffic), or a measure's
// average. A step with no row is one the splitter was not running in: no
// bar, and the tip says so. Labels under the bars where the day (or the
// month) changes, at least `gap` pixels apart.
function stepChart(kind, starts, steps, step, { W = 720, H = 140, gap = 56, max: top, unit = "", digits = 1, first = null } = {}) {
  const B = 18;
  const rows = new Map(steps.map((s) => [s.start, s]));
  const value = (s) => (kind === "traffic" ? s.heard + s.sent : s[kind]);
  const max = top ?? Math.max(kind === "traffic" ? 1 : 0.1, ...steps.map((s) => value(s) ?? 0));
  const { tick, label, tip: when } = stepNames(step, starts.length * step);
  const w = W / starts.length;
  const chart = svg("svg", { viewBox: `0 0 ${W} ${H + B}`, class: "columns", role: "img" },
    svg("line", { x1: 0, x2: W, y1: H, y2: H, class: "axis" }));
  let lastTick = -Infinity;
  starts.forEach((start, i) => {
    const s = rows.get(start);
    const x = i * w + (w > 3 ? 1 : 0), bw = Math.max(1, w - (w > 3 ? 2 : 0));
    let said;
    const g = svg("g", {});
    if (!s) said = first != null && start + step <= first ? "before the first hour kept" : "the splitter was not running";
    else if (kind === "traffic") {
      said = `${s.heard} heard · ${s.sent} sent`;
      const hh = (s.heard / max) * (H - 4), hs = (s.sent / max) * (H - 4);
      if (hh) g.append(svg("rect", { x, y: H - hh, width: bw, height: hh, rx: w > 6 ? 2 : 0, class: "s1" }));
      if (hs) g.append(svg("rect", { x, y: H - hh - hs - (hh ? 2 : 0), width: bw, height: hs, rx: w > 6 ? 2 : 0, class: "s2" }));
    } else if (s[kind] == null) said = "no report";
    else {
      const n = s[`${kind}_reports`];
      said = `${s[kind].toFixed(digits)}${unit}, ${n} report${n === 1 ? "" : "s"}`;
      const bh = Math.max(1, (s[kind] / max) * (H - 4));
      g.append(svg("rect", { x, y: H - bh, width: bw, height: bh, rx: w > 6 ? 1 : 0, class: "s1" }));
    }
    g.prepend(tip(`${when(start)} · ${said}`));
    g.append(svg("rect", { x: i * w, y: 0, width: w, height: H, class: "hit" }));
    chart.append(g);
    const cx = i * w + w / 2;
    if ((i === 0 || tick(start) !== tick(start - step)) && cx - lastTick >= gap && (i === 0 || cx <= W - gap / 3)) {
      const t = svg("text", { x: i ? cx : 0, y: H + 13, class: "tick", "text-anchor": i ? "middle" : "start" });
      t.textContent = label(start, i === 0);
      chart.append(t);
      lastTick = i ? cx : gap / 2;
    }
  });
  return chart;
}

// A measure over the last day, for a card: the kept hours, with what the
// radio said last (or what the hours say, after a restart).
function dayBars(kind, samples, { unit = "", digits = 1, max, low = false, W }) {
  const values = samples.map((s) => s.v);
  const steps = day.steps.filter((s) => s[kind] != null);
  const kept = steps.map((s) => s[kind]);
  const pick = (v) => (low ? Math.min(...v) : Math.max(...v));
  const edge = `${low ? "low" : "peak"} ${pick([...values, ...kept]).toFixed(digits)}${unit}`;
  const now = values.length ? `now ${values[values.length - 1].toFixed(digits)}${unit}` : `last hour kept ${kept[kept.length - 1].toFixed(digits)}${unit}`;
  return el("div", {}, stepChart(kind, day.starts, day.steps, HOUR, { W, H: 48, max, unit, digits, gap: 64, first: day.first }),
    el("p", { className: "dim chart-note" }, `${now} · ${edge}`));
}
const dayHas = (kind) => day?.steps.some((s) => s[kind] != null);

// --- A chart opened: the same, bigger, over longer spans ---

const RANGES = [["24h", DAY], ["7d", 7 * DAY], ["30d", 30 * DAY], ["3m", 91 * DAY], ["1y", 365 * DAY], ["all", null]];
const STEPS = [HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, DAY, 2 * DAY, 3 * DAY, 7 * DAY, 14 * DAY, 28 * DAY];
const CHARTS = {
  traffic: { title: "traffic" },
  battery: { title: "battery", unit: " %", digits: 0, max: 100, low: true },
  util: { title: "channel use", unit: " %", digits: 1 },
};
const opened = { kind: null, range: "24h", first: null, rows: [] };
// A step's start as a spreadsheet takes it, in local time.
const stamp = (t) => {
  const d = new Date(t * 1000), two = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${two(d.getHours())}:${two(d.getMinutes())}`;
};

// The spans there is something kept for: a day always, and each longer
// one once the kept hours go back past the one before it.
function rangesKept(first) {
  const now = Date.now() / 1000;
  return RANGES.filter(([, span], i) => {
    if (i === 0) return true;
    if (first == null) return false;
    const before = RANGES[i - 1][1];
    return span == null ? first < now - RANGES[RANGES.length - 2][1] : first < now - before;
  });
}

async function openChart(kind) {
  opened.kind = kind;
  $("chart-title").textContent = CHARTS[kind].title;
  $("chart-legend").replaceChildren(kind === "traffic" ? legend() : "");
  if (!$("chart-dialog").open) $("chart-dialog").showModal();
  await drawChart();
}

async function drawChart() {
  const kind = opened.kind, spec = CHARTS[kind];
  const W = chartWidth("chart-plot");
  const now = Math.floor(Date.now() / 1000);
  const ranges = rangesKept(opened.first);
  if (!ranges.some(([k]) => k === opened.range)) opened.range = "24h";
  const span = RANGES.find(([k]) => k === opened.range)[1] ?? Math.max(DAY, now - (opened.first ?? now));
  const fit = Math.max(12, Math.floor(W / 7));
  const step = STEPS.find((s) => Math.ceil(span / s) <= fit) ?? STEPS[STEPS.length - 1];
  const starts = stepStarts(step, Math.ceil(span / step));
  let got;
  try {
    got = await readHistory(starts[0], step);
  } catch (e) {
    $("chart-plot").replaceChildren(el("p", { className: "bad" }, "could not read the kept figures"));
    return;
  }
  if (opened.kind !== kind) return;
  // The first hour kept may open longer spans: draw the pills again.
  const known = opened.first;
  opened.first = got.first;
  if (known !== got.first && rangesKept(got.first).length !== ranges.length) return drawChart();
  drawRanges(ranges);

  const steps = got.steps;
  const narrow = matchMedia("(max-width: 700px)").matches;
  $("chart-plot").replaceChildren(steps.length
    ? stepChart(kind, starts, steps, step, { W, H: narrow ? 120 : 180, max: spec.max, unit: spec.unit, digits: spec.digits, first: got.first, gap: 64 })
    : el("p", { className: "faint" }, "nothing kept for this span yet"));

  // What it comes to, over the span.
  const { tip: when } = stepNames(step, starts.length * step);
  const have = new Set(steps.map((s) => s.start));
  const off = starts.filter((t) => got.first != null && t + step > got.first && !have.has(t)).length;
  const missing = off > 0 ? ` · ${off} ${step === HOUR ? "hour" : "step"}${off === 1 ? "" : "s"} with the splitter not running` : "";
  let note, head, cells, raw, rawHead;
  if (kind === "traffic") {
    const heard = steps.reduce((n, s) => n + s.heard, 0), sent = steps.reduce((n, s) => n + s.sent, 0);
    note = `${heard.toLocaleString()} heard · ${sent.toLocaleString()} sent`;
    head = ["when", "heard", "sent"];
    cells = (s) => [when(s.start), s.heard.toLocaleString(), s.sent.toLocaleString()];
    rawHead = ["start", "heard", "sent"];
    raw = (s) => [s.heard, s.sent];
  } else {
    const said = steps.filter((s) => s[kind] != null);
    const n = said.reduce((a, s) => a + s[`${kind}_reports`], 0);
    const avg = n ? said.reduce((a, s) => a + s[kind] * s[`${kind}_reports`], 0) / n : null;
    const values = said.map((s) => s[kind]);
    const edge = spec.low ? `low ${Math.min(...values).toFixed(spec.digits)}` : `peak ${Math.max(...values).toFixed(spec.digits)}`;
    note = avg == null ? "no report in this span" : `average ${avg.toFixed(spec.digits)}${spec.unit} · ${edge}${spec.unit} · ${n} reports`;
    head = ["when", "average", "reports"];
    cells = (s) => [when(s.start), s[kind] == null ? "—" : `${s[kind].toFixed(spec.digits)}${spec.unit}`, String(s[`${kind}_reports`])];
    rawHead = ["start", `${kind}${spec.unit.trim() ? ` ${spec.unit.trim()}` : ""}`, "reports"];
    raw = (s) => [s[kind] == null ? "" : s[kind].toFixed(2), s[`${kind}_reports`]];
  }
  const each = step === HOUR ? "an hour" : step < DAY ? `${step / HOUR} hours` : step === DAY ? "a day" : `${step / DAY} days`;
  $("chart-note").textContent = `${note} · a bar is ${each}${missing}`;
  opened.rows = [rawHead, ...steps.map((s) => [stamp(s.start), ...raw(s)])];
  $("chart-table").replaceChildren(el("table", {},
    el("thead", {}, el("tr", {}, ...head.map((h, i) => el("th", { className: i ? "n" : "" }, h)))),
    el("tbody", {}, ...steps.slice().reverse().map((s) =>
      el("tr", {}, ...cells(s).map((c, i) => el("td", { className: i ? "n" : "" }, c)))))));
}

function drawRanges(ranges) {
  const box = $("chart-ranges");
  const at = Math.max(0, ranges.findIndex(([k]) => k === opened.range));
  box.style.setProperty("--n", ranges.length);
  box.style.setProperty("--at", at);
  // Built again only when the spans change, so the keys stay on them.
  const keys = ranges.map(([k]) => k).join();
  if (box.dataset.keys !== keys) {
    box.dataset.keys = keys;
    box.replaceChildren(el("span", { className: "thumb", "aria-hidden": "true" }), ...ranges.map(([k]) => {
      const input = el("input", { type: "radio", name: "chart-range", value: k });
      input.addEventListener("change", () => {
        opened.range = k;
        drawChart();
      });
      return el("label", {}, input, k);
    }));
  }
  for (const input of box.querySelectorAll("input")) input.checked = input.value === opened.range;
}

$("chart-close").addEventListener("click", () => $("chart-dialog").close());
$("chart-table-toggle").addEventListener("click", () => {
  const open = $("chart-table").hidden;
  $("chart-table").hidden = !open;
  $("chart-table-toggle").setAttribute("aria-expanded", String(open));
});
// What is shown, tab separated, oldest first: pasted, a spreadsheet makes
// columns of it. Away from https or localhost the browser keeps the
// clipboard: the table is shown and selected instead, to copy by hand.
$("chart-copy").addEventListener("click", async () => {
  const button = $("chart-copy");
  const tsv = opened.rows.map((r) => r.join("\t")).join("\n");
  let done = "copied";
  try {
    await navigator.clipboard.writeText(`${tsv}\n`);
  } catch {
    if ($("chart-table").hidden) $("chart-table-toggle").click();
    getSelection().selectAllChildren($("chart-table"));
    done = "selected: copy it with ctrl+c";
  }
  button.classList.add("done");
  button.title = done;
  setTimeout(() => (button.classList.remove("done"), (button.title = "Copy what is shown, to paste in a spreadsheet")), 2000);
});
$("chart-dialog").addEventListener("click", (e) => e.target === $("chart-dialog") && $("chart-dialog").close());
$("chart-dialog").addEventListener("close", () => (opened.kind = null));
for (const box of document.querySelectorAll("[data-chart]")) {
  const kind = box.dataset.chart;
  box.tabIndex = 0;
  box.setAttribute("role", "button");
  box.setAttribute("aria-label", `${CHARTS[kind].title}: open it over longer spans`);
  box.title = "Open it over longer spans";
  box.addEventListener("click", () => openChart(kind));
  box.addEventListener("keydown", (e) => {
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      openChart(kind);
    }
  });
}

// Horizontal bars: a label, heard and sent stacked, the total.
function barList(rows) {
  const max = Math.max(1, ...rows.map((r) => r.heard + r.sent));
  return el("div", { className: "bars" }, ...rows.map((r) => el("div", { className: "row", title: `${r.heard} heard · ${r.sent} sent` },
    el("span", { className: "label" }, r.label),
    el("span", { className: "track" },
      el("i", { className: "s1", style: `width: ${(r.heard / max) * 100}%` }),
      el("i", { className: "s2", style: `width: ${(r.sent / max) * 100}%` })),
    el("span", { className: "n" }, String(r.heard + r.sent)))));
}

// --- Health ---

let health = null;

async function loadHealth() {
  health = await api("/radio/health");
  await loadDay();
  drawRadio();
}

// The radio's clock, as it goes now, in minutes: the time if it is less
// than a day off (and the day, if not today), the day alone if it is more.
function radioTime() {
  const d = new Date((now() + radio.clock.ahead) * 1000), today = new Date();
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  const year = d.getFullYear() === today.getFullYear() ? {} : { year: "numeric" };
  const day = d.toLocaleDateString([], { day: "numeric", month: "short", ...year });
  if (Math.abs(radio.clock.ahead) >= 86400) return day;
  return d.toDateString() === today.toDateString() ? time : `${day} ${time}`;
}

// How far off: the two largest units at most.
function offBy(far) {
  if (far < 60) return `${far}s`;
  if (far < 3600) return `${Math.round(far / 60)}m`;
  if (far < 86400) return duration(far).replace(/ 0m$/, "");
  return `${Math.round(far / 86400)}d`;
}

// How far the radio's clock is from the splitter's, on one line. To set
// it, the clock command (t).
function radioClock() {
  const c = radio.clock;
  if (!c) return el("span", { className: "one-line dim", title: "The next packet tells it" }, "not known yet");
  const told = `As the last packet said, ${ago(c.at)}`;
  if (c.ahead == null) return el("span", { className: "one-line warn", title: `${told}: it stamps them 0. To set it, t` }, "not set");
  const off = c.ahead, far = Math.abs(off);
  const said = far <= 2 ? el("span", { className: "ok" }, "in step")
    : el("span", { className: far < 60 ? "dim" : "warn" }, `${offBy(far)} ${off > 0 ? "ahead" : "behind"}`);
  return el("span", { className: "one-line", title: far <= 2 ? told : `${told}. To set it, t` },
    el("span", { id: "rd-clock" }, radioTime()), " · ", said);
}

function duration(secs) {
  const d = Math.floor(secs / 86400), h = Math.floor(secs / 3600) % 24, m = Math.floor(secs / 60) % 60;
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${m}m`;
  return `${m}m ${secs % 60}s`;
}

// --- Apps ---

let apps = [];

async function loadApps() {
  apps = await api("/clients");
  drawStatus();
  // A line per port: who is on it, or when it was last; what it has
  // waiting; forgetting it, when it is away.
  $("apps-lines").replaceChildren(...(apps.length ? apps.map((app) => {
    const forget = app.last_seen_id != null && !app.connections.length
      ? el("button", {
          type: "button", className: "small danger", textContent: "forget",
          title: "If an app connects here again it is new: it gets nothing of what came meanwhile",
          onclick: () => confirm(`Forget the app on port ${app.port}? If it connects again it gets nothing of what came meanwhile.`) &&
            act("DELETE", `/clients/${app.port}`, `the app on ${app.port} is forgotten`),
        })
      : "";
    const who = app.connections.length
      ? app.connections.map((c) => el("div", {},
          el("span", { className: c.ready ? "ok" : "warn" }, c.ready ? "● " : "◐ "), c.peer,
          el("span", { className: "dim" }, ` · ${since(c.connected_at)}${c.ready ? "" : " · handshaking"}`)))
      : [el("div", { className: "dim" }, app.last_connected_at ? `nobody · last ${ago(app.last_connected_at)}` : "nobody, ever")];
    return el("div", { className: "line-row app-line" },
      el("span", { className: `n4 ${app.connections.length ? "ok" : "faint"}` }, String(app.port)),
      el("div", { className: "grow" }, ...who,
        app.listening ? "" : el("div", { className: "faint" }, "not listened on"),
        app.missed ? el("div", { className: "warn" }, `${app.missed} message${app.missed === 1 ? "" : "s"} waiting for it`) : ""),
      forget);
  }) : [el("p", { className: "faint" }, "…")]));
}

// --- Fields, as the protobufs describe them ---

function fieldValue(f) {
  if (f.secret) {
    return el("span", { className: f.set ? "secret" : "faint" }, f.set ? "•••••• set" : "not set",
      f.hint ? el("span", { className: "hint-v" }, ` · ${f.hint}`) : "");
  }
  let v = f.value;
  if (Array.isArray(v)) v = v.length ? v.join(", ") : "—";
  else if (v === true) v = "yes";
  else if (v === false) v = "no";
  else if (v === "" || v == null) v = "—";
  return el("span", {}, String(v), f.unit ? el("span", { className: "faint" }, ` ${f.unit}`) : "",
    f.hint ? el("span", { className: "hint-v" }, ` · ${f.hint}`) : "");
}

// A message's fields as rows; a group as a heading and its rows under it.
// The same rows in blocks that never break across columns: each group with
// all it holds, and the loose fields together first, under `loose` as their
// title, so every block starts with one and the columns start level.
function fieldBlocks(fields, { loose = "", ...opts } = {}) {
  const alone = fields.filter((f) => !f.fields.length);
  const groups = fields.filter((f) => f.fields.length);
  const parts = alone.length ? [{ name: "", label: loose, fields: alone }, ...groups] : groups;
  return parts.map((g) => fieldRows([g], opts)).filter((rows) => rows.length).map((rows) => el("div", { className: "block" }, rows));
}

function fieldRows(fields, { unset = true, find = "", depth = 0, skip = [] } = {}) {
  const rows = [];
  for (const f of fields) {
    if (skip.includes(f.name)) continue;
    if (f.fields.length) {
      const inner = fieldRows(f.fields, { unset, find, depth: depth + 1, skip });
      if (inner.length) rows.push(el("div", { className: "group", style: `--depth: ${depth}` }, f.label), ...inner);
      continue;
    }
    if (!unset && !f.set && !f.secret) continue;
    const said = !f.secret && (typeof f.value === "string" || typeof f.value === "number") ? f.value : "";
    if (find && !`${f.label} ${f.name} ${said}`.toLowerCase().includes(find)) continue;
    rows.push(el("div", { className: `field${f.set ? "" : " unset"}`, style: `--depth: ${depth}` },
      el("span", { className: "label", title: [f.help, f.name].filter(Boolean).join("\n") }, f.label),
      el("span", { className: "value" }, fieldValue(f))));
  }
  return rows;
}

// --- Configuration ---

let configJson = "";
let config = null;

async function loadConfig() {
  const answer = await api("/radio/config");
  const text = JSON.stringify(answer);
  if (text === configJson) return;
  configJson = text;
  config = answer;
  drawRadio();
}

// --- A node, opened ---

let openNode = null;

async function showNode(num) {
  openNode = num;
  const known = nodes.get(num);
  $("node-head-avatar").replaceChildren(avatar(num, known?.short_name, known?.long_name));
  $("node-title").replaceChildren(star(known), known?.long_name || hexId(num));
  $("node-head-id").textContent = hexId(num);
  if (!$("node-dialog").open) {
    $("node-body").replaceChildren(el("p", { className: "empty" }, "…"));
    $("node-dialog").showModal();
  }
  let n;
  try {
    n = await api(`/nodes/${hexId(num)}`);
  } catch {
    $("node-body").replaceChildren(el("p", { className: "empty" }, "the splitter knows nothing of it"));
    return;
  }
  if (openNode !== num) return;
  const parts = [nodeDoings(num, false)];
  if (known?.shareable) parts.push(shareLine(num));
  const t = n.traffic;
  parts.push(el("div", { className: "tiles" },
    tile("in the radio", n.local ? "it is the radio" : known?.confirmed === false ? "◌ not confirmed"
      : n.in_node_db ? "in its node database" : "not in its node database",
      known?.last_heard ? `last heard ${ago(known.last_heard)}` : null),
    tile("heard by the splitter", t ? `${t.packets} packets` : "nothing yet",
      t ? [`last ${ago(Math.floor(t.last_at / 1000))}`, t.via_mqtt ? ` · ${t.via_mqtt} by mqtt` : ""] : "since it started"),
    t && (t.last_snr != null || t.last_rssi != null)
      ? tile("signal", [t.last_snr != null ? `${t.last_snr.toFixed(1)} dB snr` : "", t.last_rssi != null ? ` · ${t.last_rssi} dBm` : ""],
        t.last_hops != null ? (t.last_hops === 0 ? "heard direct" : t.last_hops === 1 ? "1 hop away" : `${t.last_hops} hops away`) : null)
      : null));
  if (n.telemetry.length) {
    parts.push(el("h3", {}, "telemetry"), el("div", { className: "settings" }, ...n.telemetry.map((m) =>
      el("div", { className: "card" },
        el("h4", {}, m.kind, el("span", { className: "faint" }, ` ${ago(Math.floor(m.at / 1000))}`)),
        fieldRows(m.fields)))));
  }
  if (n.traceroutes.length) {
    parts.push(el("h3", {}, "traceroutes"), ...n.traceroutes.map(traceRow));
  }
  if (n.packets.length) {
    parts.push(el("h3", {}, "its last packets"), el("div", { className: "table wide-only" }, el("table", { className: "packets" },
      el("tbody", {}, n.packets.map((p) => packetRow(p, false))))),
    el("div", { className: "narrow-only" }, n.packets.map((p) => heardRow(p, num))));
  }
  if (n.info.length) {
    parts.push(el("h3", {}, "its node database entry"), el("div", { className: "card wide" }, fieldBlocks(n.info, { loose: "Node", skip: ["num", "macaddr"] })));
  }
  $("node-body").replaceChildren(...parts);
}

$("node-close").addEventListener("click", () => $("node-dialog").close());
$("node-dialog").addEventListener("close", () => (openNode = null));
$("node-dialog").addEventListener("click", (e) => {
  if (e.target === $("node-dialog")) $("node-dialog").close();
});
// Any node shown in the sections opens on a click, but those in the
// conversations' list, where a click opens the conversation.
document.addEventListener("click", (e) => {
  const target = e.target.closest("[data-node]");
  if (!target || target.closest(".chat-item, header, #node-dialog .head, #nodes-rows, #nd-detail .identity")) return;
  showNode(Number(target.dataset.node));
});

// --- Nodes ---

let nodeList = [];
let sort = { key: "heard", dir: -1 };

const SORTS = {
  name: (n) => (n.long_name || n.id).toLowerCase(),
  id: (n) => n.id,
  hw: (n) => n.hw_model || "",
  role: (n) => n.role || "",
  hops: (n) => n.hops_away ?? 99,
  snr: (n) => n.snr ?? -999,
  battery: (n) => n.battery_level ?? -1,
  heard: (n) => n.last_heard ?? 0,
};

async function loadNodes() {
  nodeList = await api("/nodes");
  nodes.clear();
  for (const n of nodeList) nodes.set(n.num, n);
  drawNodes();
  drawRadio();
}

function battery(n) {
  if (n.battery_level == null) return "—";
  // Powered nodes often report no voltage, as 0 or below.
  const volts = n.voltage > 0 ? ` ${n.voltage.toFixed(2)} V` : "";
  return n.battery_level > 100 ? `⚡ powered${volts}` : `${n.battery_level}%${volts}`;
}

// The nodes: the list on one side, the one chosen on the other, at a
// glance; all of it, in the node's dialog. On a narrow screen there is no
// other side: a node chosen opens its dialog.
let chosen = null;
let shownNodes = [];
const wide = () => matchMedia("(min-width: 1000px)").matches;

// A favourite's star, or an ignored node's mark, before its name.
// Or ◌ for one only heard since the radio's node database was last read:
// the radio has not said it keeps it, and may have dropped it when full.
const UNCONFIRMED = "Heard since the radio's node database was last read: the radio has not said it keeps it (a resync tells)";
const star = (n) => (n?.favorite ? el("span", { className: "star", title: "A favourite in the radio" }, "★ ")
  : n?.ignored ? el("span", { className: "ignored-mark", title: "Ignored by the radio: what it sends is dropped" }, "⊘ ")
    : n?.confirmed === false ? el("span", { className: "unconfirmed-mark", title: UNCONFIRMED }, "◌ ") : "");

const hopsOf = (n) => (n.hops_away == null ? "?" : n.hops_away === 0 ? "direct" : String(n.hops_away));

function drawNodes() {
  const filter = $("nodes-filter").value.trim().toLowerCase();
  const heard = Number($("nodes-heard").value) || 0;
  const hops = $("nodes-hops").value;
  const now = Date.now() / 1000;
  // The radio's own node has its section: radio.
  const shown = nodeList.filter((n) => !n.local)
    .filter((n) => !filter || [n.long_name, n.short_name, n.id, n.hw_model].some((v) => (v || "").toLowerCase().includes(filter)))
    .filter((n) => !heard || (n.last_heard && now - n.last_heard <= heard))
    .filter((n) => hops === "" || (n.hops_away != null && n.hops_away <= Number(hops)));
  // Favourites first, whatever the order.
  const by = SORTS[sort.key];
  shown.sort((a, b) => {
    if (a.favorite !== b.favorite) return a.favorite ? -1 : 1;
    const [x, y] = [by(a), by(b)];
    return (x < y ? -1 : x > y ? 1 : 0) * sort.dir;
  });
  shownNodes = shown;
  const all = nodeList.filter((n) => !n.local).length;
  $("nd-count-list").textContent = shown.length === all ? String(all) : `${shown.length}/${all}`;
  if (wide() && (chosen == null || !nodes.has(chosen)) && shown.length) chosen = shown[0].num;
  $("nodes-rows").replaceChildren(...(shown.length ? shown.map((n) => {
    const low = n.battery_level != null && n.battery_level <= 20;
    const row = el("tr", { className: n.num === chosen ? "chosen" : "", onclick: () => chooseNode(n.num, true) },
      el("td", { className: "av" }, avatar(n.num, n.short_name, n.long_name)),
      el("td", { className: `name${n.ignored ? " ignored" : ""}` }, star(n), n.long_name || el("span", { className: "faint" }, "unnamed"),
        n.via_mqtt ? el("span", { className: "mqtt" }, " mqtt") : ""),
      el("td", { className: "dim wide" }, n.id),
      el("td", { className: "dim wide hw" }, n.hw_model || "—"),
      el("td", { className: "dim mid" }, n.role || "—"),
      el("td", { className: "num" }, hopsOf(n)),
      el("td", { className: "num mid" }, n.snr == null ? "" : n.snr.toFixed(1)),
      el("td", { className: `num${low ? " bad" : ""}` }, n.battery_level == null ? "" : n.battery_level > 100 ? "powered" : `${n.battery_level} %`),
      el("td", { className: "num dim" }, n.last_heard ? ago(n.last_heard).replace(" ago", "") : "never"));
    row.dataset.num = String(n.num);
    return row;
  }) : [el("tr", {}, el("td", { colSpan: 9, className: "empty" }, filter || heard || hops !== "" ? "no node matches" : "no nodes"))]));
  if (wide()) drawDetail();
}

// A node chosen: on a desk it shows on the other side; on a narrow screen,
// or asked from the keyboard, its dialog opens.
function chooseNode(num, clicked = false) {
  if (!wide()) return clicked && showNode(num);
  chosen = num;
  for (const tr of $("nodes-rows").children) tr.classList.toggle("chosen", tr.dataset.num === String(num));
  $("nodes-rows").querySelector("tr.chosen")?.scrollIntoView({ block: "nearest" });
  drawDetail();
}

function stepNode(by) {
  if (!shownNodes.length) return;
  const at = shownNodes.findIndex((n) => n.num === chosen);
  const next = shownNodes[Math.max(0, Math.min(shownNodes.length - 1, at < 0 ? 0 : at + by))];
  if (wide()) chooseNode(next.num);
  else chosen = next.num, showNode(next.num);
}

// What a node's telemetry says last of one thing, with its unit.
function told(n, kind, name) {
  const m = n.telemetry.find((t) => t.kind === kind);
  const f = m && leaves(m.fields).find((x) => x.name === name);
  return f && f.set ? f : null;
}
const sayNum = (f, digits, unit) => (f ? `${Number(f.value).toFixed(digits)}${unit}` : "");

let detailAsked = 0;

async function drawDetail() {
  const num = chosen;
  const known = num != null ? nodes.get(num) : null;
  if (!known) {
    $("nd-detail").replaceChildren(el("p", { className: "faint" }, shownNodes.length ? "choose a node" : ""));
    return;
  }
  const asked = ++detailAsked;
  let n;
  try {
    n = await api(`/nodes/${hexId(num)}`);
  } catch {
    n = null;
  }
  if (asked !== detailAsked) return;
  const parts = [
    el("div", { className: "identity" },
      avatar(num, known.short_name, known.long_name),
      el("div", {}, el("div", { className: "name" }, star(known), known.long_name || "unnamed"),
        el("div", { className: "dim" }, `${known.id} · ${num >>> 0}`)),
      known.shareable ? el("button", { type: "button", className: "share", title: "Share this node: its QR code (q)",
        "aria-label": "Share this node", innerHTML: QR_ICON, onclick: () => openContact(num) }) : ""),
    el("dl", { className: "kv" }, ...kv(nodeFacts(known, n).map(([k, v]) => [k, el("span", { title: typeof v === "string" ? v : "" }, v)]))),
  ];
  if (n?.packets?.length) {
    parts.push(el("h2", {}, "last packets"), el("div", { className: "lastp" }, n.packets.slice(0, 5).map((p) =>
      el("div", { className: "line-row", title: "click to open it", "data-seq": p.seq }, el("span", { className: "dim" }, hm(Math.floor(p.at / 1000))),
        el("span", { className: "port", title: p.port || "" }, p.port ? p.port.replace(/_APP$/, "") : "encrypted"), el("span", { className: "clip", title: p.summary }, p.summary)))));
  }
  parts.push(nodeDoings(num, true));
  $("nd-detail").replaceChildren(...parts);
}

// What there is to say of a node, a line each, short enough for one.
function nodeFacts(known, n) {
  const t = n?.traffic;
  const num = (kind, name, digits, unit) => (n && told(n, kind, name) ? sayNum(told(n, kind, name), digits, unit) : "");
  const uptime = n && told(n, "device", "uptime_seconds");
  const facts = [
    ["hardware", known.hw_model || "—"],
    ["role", known.role || "—"],
    ["heard", known.last_heard ? ago(known.last_heard) : el("span", { className: "faint" }, "never")],
    ["hops", joined(known.hops_away == null ? "?" : known.hops_away === 0 ? "direct" : known.hops_away === 1 ? "1 hop" : `${known.hops_away} hops`,
      known.via_mqtt && "by mqtt")],
    known.snr != null || t?.last_rssi != null ? ["signal", joined(known.snr != null && `snr ${known.snr.toFixed(1)} dB`, t?.last_rssi != null && `rssi ${t.last_rssi} dBm`)] : null,
    known.position ? ["position", `${known.position.latitude.toFixed(5)}, ${known.position.longitude.toFixed(5)}`] : null,
    known.position?.altitude != null ? ["altitude", `${known.position.altitude} m`] : null,
    known.battery_level != null ? ["battery", known.battery_level > 100 ? "powered" : `${known.battery_level} %`] : null,
    known.voltage > 0 ? ["voltage", `${known.voltage.toFixed(2)} V`] : null,
    num("device", "channel_utilization", 1, " %") ? ["channel", num("device", "channel_utilization", 1, " %")] : null,
    num("device", "air_util_tx", 1, " %") ? ["air tx", num("device", "air_util_tx", 1, " %")] : null,
    uptime ? ["uptime", duration(Number(uptime.value))] : null,
    num("environment", "temperature", 1, " °C") ? ["temp.", num("environment", "temperature", 1, " °C")] : null,
    num("environment", "relative_humidity", 0, " %") ? ["humidity", num("environment", "relative_humidity", 0, " %")] : null,
    num("environment", "barometric_pressure", 0, " hPa") ? ["pressure", num("environment", "barometric_pressure", 0, " hPa")] : null,
    ["packets", t ? `${t.packets} since the splitter started` : el("span", { className: "faint" }, "none since the splitter started")],
    t?.via_mqtt ? ["by mqtt", String(t.via_mqtt)] : null,
    known.confirmed === false ? ["radio", el("span", { className: "dim", title: UNCONFIRMED }, "◌ not confirmed since the last sync")]
      : n && !n.in_node_db ? ["radio", el("span", { className: "warn" }, "not in its node database")] : null,
  ];
  return facts.filter(Boolean);
}

// What can be done with a node: in its side, with the keys; in its dialog,
// which a narrow screen has instead, without.
function nodeDoings(num, keys) {
  const dm = messages.some((m) => chatOf(m).id === `dm${num}`);
  const close = () => $("node-dialog").open && $("node-dialog").close();
  const button = (key, label, onclick, title, danger) => el("button", { type: "button", className: danger ? "danger" : "", title, onclick },
    keys ? el("kbd", {}, key) : "", label);
  return el("div", { className: "doings" },
    keys ? button("↵", "all", () => showNode(num), "All the splitter knows of it (enter)") : "",
    dm ? button("c", "chat", () => (close(), chatWith(num)), "The conversation with it") : "",
    button("l", "packets", () => (close(), packetsOf(num)), "Its packets, in traffic"),
    button("del", "forget…", () => forgetNode(num), "Forget it: from the radio, its messages, or both", true));
}

function chatWith(num) {
  openChat = `dm${num}`;
  show("chat");
  refreshShown();
  drawChats();
}

function packetsOf(num) {
  $("f-node").value = hexId(num);
  // Our own node's are ours: shown, they need the switch on.
  if (num === radio?.node?.num && !$("f-ours").checked) setOurs(true);
  packetsAsked++;
  packets = [];
  chosenSeq = null;
  show("traffic");
  refreshShown();
}

// Forget a node: from the radio's node database, its messages kept here,
// or both, as chosen.
let forgetting = null;
function forgetNode(num) {
  forgetting = num;
  const name = nodes.get(num)?.long_name || hexId(num);
  const kept = messages.filter((m) => m.from === num || m.to === num).length;
  $("forget-title").textContent = `forget ${name}`;
  $("forget-radio").checked = nodes.has(num);
  $("forget-radio").disabled = !nodes.has(num);
  $("forget-messages").checked = false;
  $("forget-messages").disabled = !kept;
  $("forget-count").textContent = kept ? `(${kept}${messages.length >= CHAT_LIMIT ? "+" : ""})` : "(none)";
  $("forget-go").disabled = !$("forget-radio").checked;
  $("forget-dialog").showModal();
}
for (const id of ["forget-radio", "forget-messages"]) {
  $(id).addEventListener("change", () => ($("forget-go").disabled = !$("forget-radio").checked && !$("forget-messages").checked));
}
$("forget-close").addEventListener("click", () => $("forget-dialog").close());
$("forget-cancel").addEventListener("click", () => $("forget-dialog").close());
$("forget-dialog").addEventListener("click", (e) => e.target === $("forget-dialog") && $("forget-dialog").close());
$("forget-go").addEventListener("click", async () => {
  const num = forgetting;
  const name = nodes.get(num)?.long_name || hexId(num);
  const [radioToo, messagesToo] = [$("forget-radio").checked, $("forget-messages").checked];
  $("forget-dialog").close();
  if ($("node-dialog").open) $("node-dialog").close();
  if (messagesToo && await act("DELETE", `/messages?node=${encodeURIComponent(hexId(num))}`, (r) => `${r.deleted} of ${name}'s messages deleted`)) reloadMessages();
  if (radioToo) await act("DELETE", `/nodes/${hexId(num)}`, `${name} removed; the radio's node database is read again`);
});

// The order the o key goes through.
const ORDERS = ["heard", "name", "hops", "snr", "battery"];
function orderBy(key) {
  sort = { key, dir: sort.key === key ? -sort.dir : key === "name" || key === "id" || key === "hw" || key === "hops" ? 1 : -1 };
  for (const other of document.querySelectorAll("#nodes-head [data-sort]")) other.removeAttribute("aria-sort");
  document.querySelector(`#nodes-head [data-sort="${key}"]`).setAttribute("aria-sort", sort.dir > 0 ? "ascending" : "descending");
  drawNodes();
}

$("nodes-filter").addEventListener("input", drawNodes);
// Enter in the box: to the first found, and the keys are the list's again.
$("nodes-filter").addEventListener("keydown", (e) => {
  if (e.key !== "Enter") return;
  e.preventDefault();
  $("nodes-filter").blur();
  if (shownNodes.length) chooseNode(shownNodes[0].num, true);
});
for (const id of ["nodes-heard", "nodes-hops"]) {
  $(id).value = localStorage.getItem(`tasticsplitter.${id}`) ?? "";
  // Chosen, the keys are the section's again.
  $(id).addEventListener("change", () => (localStorage.setItem(`tasticsplitter.${id}`, $(id).value), $(id).blur(), drawNodes()));
}
for (const th of document.querySelectorAll("#nodes-head [data-sort]")) th.addEventListener("click", () => orderBy(th.dataset.sort));

// --- Chat: what is kept, as conversations, to read ---

const CHAT_LIMIT = 500;
let messages = [];
let openChat = null;
const timeOf = (at) => new Date(at * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });

function dayOf(at) {
  const when = new Date(at * 1000);
  const today = new Date();
  const start = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((start(today) - start(when)) / 86_400_000);
  if (days === 0) return "today";
  if (days === 1) return "yesterday";
  return when.toLocaleDateString([], { weekday: "long", day: "numeric", month: "long",
    year: when.getFullYear() === today.getFullYear() ? undefined : "numeric" });
}

// A message's conversation: its channel, or the other node of a direct one.
function chatOf(m) {
  const me = radio?.node?.num;
  if (m.to === BROADCAST) return { id: `ch${m.channel}`, kind: "channel", channel: m.channel };
  const other = m.from === me || m.sent_by_port != null ? m.to : m.from;
  return { id: `dm${other}`, kind: "direct", node: other };
}

function chatTitle(chat) {
  if (chat.kind === "channel") return `#${chatName(chat.channel)}`;
  return nodes.get(chat.node)?.long_name || hexId(chat.node);
}
const chatName = (index) => radio?.channels?.find((c) => c.index === index)?.name ?? String(index);

async function loadMessages() {
  messages = await api(`/messages?limit=${CHAT_LIMIT}`);
  drawChats();
}

// The conversations shown, in order, as j and k go through them.
let chatShown = [];

function drawChats() {
  const chats = new Map();
  // Every channel of the radio's, said in or not.
  for (const c of radio?.channels || []) chats.set(`ch${c.index}`, { id: `ch${c.index}`, kind: "channel", channel: c.index, messages: [] });
  for (const m of messages) {
    const chat = chatOf(m);
    if (!chats.has(chat.id)) chats.set(chat.id, { ...chat, messages: [] });
    chats.get(chat.id).messages.push(m);
  }
  // Channels first, by index; then direct ones, the most recent first.
  const list = [...chats.values()].sort((a, b) =>
    a.kind !== b.kind ? (a.kind === "channel" ? -1 : 1)
      : a.kind === "channel" ? a.channel - b.channel : b.messages[0].received_at - a.messages[0].received_at);
  const wanted = $("chat-find").value.trim().toLowerCase();
  chatShown = wanted
    ? list.filter((chat) => chatTitle(chat).toLowerCase().includes(wanted) || (chat.kind === "channel" && String(chat.channel) === wanted)
      || (chat.kind === "direct" && (hexId(chat.node).includes(wanted) || nodes.get(chat.node)?.short_name?.toLowerCase().includes(wanted))))
    : list;
  if (!openChat || !chats.has(openChat)) openChat = list[0]?.id ?? null;
  $("chat-items").replaceChildren(...(chatShown.length ? chatShown.map((chat) => {
    const last = chat.messages[0];
    const item = el("button", { type: "button", className: `chat-item${chat.id === openChat ? " open" : ""}${last ? "" : " empty-chat"}`, "data-chat": chat.id },
      el("span", { className: "t" },
        chat.kind === "direct" ? avatar(chat.node, nodes.get(chat.node)?.short_name, nodes.get(chat.node)?.long_name)
          : el("span", { className: "n" }, String(chat.channel)),
        el("b", {}, chatTitle(chat)), last ? el("small", {}, ago(last.received_at)) : ""),
      el("span", { className: "last" }, last ? `${speaker(last)}: ${last.emoji ? `reacted ${last.text}` : shown(last.text)}` : "nothing kept yet"));
    item.addEventListener("click", () => openChatId(chat.id));
    return item;
  }) : [el("p", { className: "empty" }, list.length ? "none by that name" : "nothing kept")]));
  drawChat(chats.get(openChat));
}

function openChatId(id) {
  openChat = id;
  drawChats();
  document.querySelector(`#chat-items [data-chat="${id}"]`)?.scrollIntoView({ block: "nearest" });
}

// The one before or after among those shown.
function stepChat(by) {
  if (!chatShown.length) return;
  const at = chatShown.findIndex((c) => c.id === openChat);
  const next = at < 0 ? 0 : Math.max(0, Math.min(chatShown.length - 1, at + by));
  openChatId(chatShown[next].id);
}

$("chat-find").addEventListener("input", drawChats);
// Down or Enter from the box opens the first one found, and leaves it.
$("chat-find").addEventListener("keydown", (e) => {
  if ((e.key === "ArrowDown" || e.key === "Enter") && chatShown.length) {
    e.preventDefault();
    openChatId(chatShown[0].id);
    e.target.blur();
  }
});

function speaker(m) {
  return m.sent_by_port != null ? `app ${m.sent_by_port}` : nodes.get(m.from)?.short_name || nodes.get(m.from)?.long_name || hexId(m.from);
}

function drawChat(chat) {
  if (!chat) {
    $("chat-head").replaceChildren();
    $("chat-lines").replaceChildren(el("p", { className: "empty" }, "no messages kept"));
    return;
  }
  if (!chat.messages.length) {
    $("chat-head").replaceChildren(el("h3", {}, chatTitle(chat)), el("small", {}, `channel ${chat.channel} · nothing kept`));
    $("chat-lines").replaceChildren(el("p", { className: "empty" }, `nothing said in ${chatTitle(chat)} since the splitter keeps it`));
    $("chat-lines").dataset.chat = chat.id;
    return;
  }
  const sub = chat.kind === "channel" ? `channel ${chat.channel}` : `direct with ${hexId(chat.node)}`;
  $("chat-head").replaceChildren(el("h3", {}, chatTitle(chat)), el("small", {}, `${sub} · ${chat.messages.length} kept`));
  const lines = [];
  let day = null;
  // A reaction is said in words: what to, by whom, of the messages kept.
  const byPacket = new Map(chat.messages.map((m) => [m.packet_id, m]));
  const said = (m) => {
    if (!m.emoji) return shown(m.text);
    const to = byPacket.get(m.reply_to);
    if (!to) return el("span", { className: "reacts" }, `reacts ${m.text} to a message no longer kept`);
    const whose = to.sent_by_port != null ? `app ${to.sent_by_port}'s` : `${nodes.get(to.from)?.long_name || hexId(to.from)}'s`;
    const quote = shown(to.text.length > 60 ? `${to.text.slice(0, 60)}…` : to.text);
    return el("span", { className: "reacts" }, `reacts ${m.text} to ${whose} “${quote}”`);
  };
  for (const m of [...chat.messages].reverse()) {
    const d = dayOf(m.received_at);
    if (d !== day) lines.push(el("div", { className: "day", role: "separator" }, (day = d)));
    const node = nodes.get(m.from);
    lines.push(el("div", { className: "line" },
      el("time", { title: new Date(m.received_at * 1000).toLocaleString() }, timeOf(m.received_at)),
      el("span", { className: "nick tinted", style: nodeStyle(m.from), title: `${node?.long_name || ""} ${hexId(m.from)}`.trim(), "data-node": String(m.from) },
        node?.long_name || hexId(m.from)),
      el("span", { className: "bar-v" }, "│"),
      el("span", { className: "text" }, said(m),
        m.sent_by_port != null ? el("span", { className: "q" }, `  · sent by the app on ${m.sent_by_port}`) : "")));
  }
  const pane = $("chat-lines");
  if (pane.dataset.chat !== chat.id) chatAtEnd = true;
  pane.replaceChildren(...lines);
  if (chatAtEnd) pane.scrollTop = pane.scrollHeight;
  pane.dataset.chat = chat.id;
}
$("chat-lines").addEventListener("scroll", () => {
  const pane = $("chat-lines");
  if (pane.clientHeight) chatAtEnd = pane.scrollHeight - pane.scrollTop - pane.clientHeight < 40;
});

// --- Traffic: the packet log ---

const LOG_SHOWN = 500;
let packets = [];

const ORIGINS = { mesh: "", local: "the radio", app: "app", panel: "panel" };

// The node box takes an !id, a number, or a name: the first node whose
// short or long name it starts.
function nodeAsked() {
  const v = $("f-node").value.trim();
  if (!v) return null;
  const hex = v.match(/^!?([0-9a-f]{8})$/i);
  if (hex) return parseInt(hex[1], 16);
  if (/^\d+$/.test(v)) return Number(v);
  const low = v.toLowerCase();
  const all = [...nodes.values()];
  const hit = all.find((n) => n.short_name?.toLowerCase() === low || n.long_name?.toLowerCase() === low)
    ?? all.find((n) => n.long_name?.toLowerCase().startsWith(low) || n.short_name?.toLowerCase().startsWith(low))
    ?? all.find((n) => n.long_name?.toLowerCase().includes(low));
  return hit ? hit.num : undefined;
}

function filterQuery() {
  const q = new URLSearchParams();
  for (const [key, id] of [["origin", "f-origin"], ["port", "f-port"], ["channel", "f-channel"]]) {
    const v = $(id).value.trim();
    if (v) q.set(key, v);
  }
  const num = nodeAsked();
  if (num != null) q.set("node", hexId(num));
  if (!$("f-ours").checked && radio?.node) q.set("not_from", hexId(radio.node.num));
  return q;
}

// What the log shows, said beside the filters.
function drawFilterSaid() {
  const num = nodeAsked();
  const parts = [];
  if (num === undefined) parts.push(el("span", { className: "warn" }, "no such node"));
  else if (num != null) parts.push(`${nodes.get(num)?.long_name || hexId(num)}'s`);
  parts.push(`${packets.length}${packets.length >= LOG_SHOWN ? "+" : ""} shown`);
  if (!$("f-live").checked) parts.push(el("span", { className: "warn" }, "paused"));
  $("f-said").replaceChildren(...joined(...parts));
}

function who(num) {
  if (num === BROADCAST) return el("span", { className: "faint" }, "everyone");
  const node = nodes.get(num);
  return el("span", { className: "who", title: hexId(num) }, avatar(num, node?.short_name, node?.long_name));
}

function packetRow(p, fresh) {
  const time = new Date(p.at);
  const chosenRow = current === "traffic" && p.seq === chosenSeq;
  const origin = p.origin.kind === "app" ? `app ${p.origin.port}` : ORIGINS[p.origin.kind];
  const flags = [p.via_mqtt ? "mqtt" : "", p.pki ? "pki" : "", p.want_ack ? "ack?" : ""].filter(Boolean).join(" ");
  const outcome = p.outcome ? el("span", { className: p.outcome === "ACK" ? "ok" : "bad" }, ` ${p.outcome === "ACK" ? "✓" : "✗ " + p.outcome}`) : "";
  return el("tr", { className: `${p.origin.kind}${fresh ? " fresh" : ""}${chosenRow ? " chosen" : ""}`, title: "click to open it", "data-seq": p.seq },
    el("td", { className: "dim", title: time.toLocaleString() }, timeOf(p.at / 1000)),
    el("td", {}, who(p.from), origin ? el("span", { className: "origin" }, ` ${origin}`) : ""),
    el("td", {}, who(p.to)),
    el("td", { className: "dim", title: `channel ${p.channel}` }, channelName(p.channel)),
    el("td", { className: "port" }, p.port || el("span", { className: "faint" }, "encrypted")),
    el("td", { className: "what" }, p.summary, outcome),
    el("td", { className: "num" }, p.snr == null ? "" : p.snr.toFixed(1)),
    el("td", { className: "num" }, p.rssi == null ? "" : String(p.rssi)),
    el("td", { className: "num", title: p.hop_start ? `of ${p.hop_start}` : "" }, p.hops == null ? "" : String(p.hops)),
    el("td", { className: "faint" }, flags));
}

// A packet of a node's where the table does not fit: when, what and how
// well on a line; with whom and what it says under it.
function heardRow(p, num) {
  const sent = p.from === num;
  const outcome = p.outcome ? el("span", { className: p.outcome === "ACK" ? "ok" : "bad" }, ` ${p.outcome === "ACK" ? "✓" : "✗ " + p.outcome}`) : "";
  return el("div", { className: "heard-row" },
    el("span", { className: "dim", title: new Date(p.at).toLocaleString() }, timeOf(p.at / 1000)),
    el("span", { className: "port" }, p.port ? p.port.replace(/_APP$/, "") : "encrypted"),
    el("span", { className: "dim" }, joined(p.snr == null ? null : `${p.snr.toFixed(1)} dB`, p.hops == null ? null : `${p.hops} hop${p.hops === 1 ? "" : "s"}`)),
    el("div", { className: "what" }, el("span", { className: "faint" }, sent ? "to " : "from "), who(sent ? p.to : p.from), " ", p.summary, outcome));
}

// A packet of the log where the table does not fit: when, what and how
// well on a line; who to whom and what it says under it.
function logLine(p, fresh) {
  const outcome = p.outcome ? el("span", { className: p.outcome === "ACK" ? "ok" : "bad" }, ` ${p.outcome === "ACK" ? "✓" : "✗ " + p.outcome}`) : "";
  const origin = p.origin.kind === "app" ? `app ${p.origin.port}` : ORIGINS[p.origin.kind];
  return el("div", { className: `heard-row log-row ${p.origin.kind}${fresh ? " fresh" : ""}`, "data-seq": p.seq },
    el("span", { className: "dim", title: new Date(p.at).toLocaleString() }, timeOf(p.at / 1000)),
    el("span", { className: "port" }, p.port ? p.port.replace(/_APP$/, "") : "encrypted"),
    el("span", { className: "dim" }, joined(p.snr == null ? null : `${p.snr.toFixed(1)} dB`, p.hops == null ? null : `${p.hops} hop${p.hops === 1 ? "" : "s"}`, origin || null)),
    el("div", { className: "what" }, who(p.from), el("span", { className: "faint" }, " → "), who(p.to), " ", p.summary, outcome));
}

// --- The packet inspector ---

// A packet opened, from any list of them but a window's: who to whom, what
// it says, every field of its header and payload, and its bytes.
async function showPacket(seq) {
  $("packet-head").replaceChildren();
  $("packet-title").textContent = "packet";
  $("packet-body").replaceChildren(el("p", { className: "empty" }, "…"));
  if (!$("packet-dialog").open) $("packet-dialog").showModal();
  let d;
  try {
    d = await api(`/packets/${seq}`);
  } catch {
    $("packet-body").replaceChildren(el("p", { className: "empty" }, "gone from the log: it keeps the last packets only"));
    return;
  }
  const name = (num) => (num === BROADCAST ? "everyone" : nodes.get(num)?.long_name || hexId(num));
  const port = d.port ? d.port.replace(/_APP$/, "") : "encrypted";
  $("packet-head").replaceChildren(who(d.from), el("span", { className: "faint" }, "→"), who(d.to));
  $("packet-title").textContent = port;
  const origin = d.origin.kind === "app" ? `app ${d.origin.port}` : d.origin.kind === "mesh" ? "heard from the mesh" : ORIGINS[d.origin.kind];
  const outcome = d.outcome ? el("span", { className: d.outcome === "ACK" ? "ok" : "bad" }, d.outcome) : null;
  const parts = [
    d.text != null ? el("blockquote", { className: "said-text" }, shown(d.text)) : el("p", { className: "said-summary" }, d.summary),
    el("dl", { className: "kv packet-kv" }, ...kv([
      ["when", `${new Date(d.at).toLocaleString()} · ${ago(Math.floor(d.at / 1000))}`],
      ["from", [name(d.from), el("span", { className: "dim" }, ` ${hexId(d.from)}`)]],
      ["to", d.to === BROADCAST ? "everyone" : [name(d.to), el("span", { className: "dim" }, ` ${hexId(d.to)}`)]],
      ["origin", origin],
      ["channel", `${channelName(d.channel)} · ${d.channel}`],
      ["port", [d.port || "encrypted", d.payload_type ? el("span", { className: "dim" }, ` · ${d.payload_type}`) : ""]],
      ["size", `${d.size} bytes`],
      d.hops != null || d.hop_start != null ? ["hops", d.hops != null ? `${d.hops}${d.hop_start ? ` of ${d.hop_start}` : ""}` : `up to ${d.hop_start}`] : null,
      d.snr != null || d.rssi != null ? ["signal", joined(d.snr != null ? `snr ${d.snr.toFixed(1)} dB` : null, d.rssi != null ? `rssi ${d.rssi} dBm` : null)] : null,
      d.relay != null ? ["relayed by", `a node ending in ${d.relay.toString(16).padStart(2, "0")}`] : null,
      ["id", `${d.id} · 0x${(d.id >>> 0).toString(16).padStart(8, "0")}`],
      d.request_id ? ["answers", `0x${(d.request_id >>> 0).toString(16).padStart(8, "0")}`] : null,
      d.via_mqtt || d.pki || d.want_ack ? ["flags", joined(d.via_mqtt ? "by mqtt" : null, d.pki ? "pki" : null, d.want_ack ? "wants an ack" : null)] : null,
      outcome ? ["outcome", outcome] : null,
    ])),
  ];
  if (d.payload.length) {
    parts.push(el("h3", {}, "payload", el("span", { className: "faint" }, ` · ${d.payload_type}`)), el("div", { className: "card" }, fieldRows(d.payload, { unset: false })));
  }
  if (d.header.length) parts.push(el("h3", {}, "header"), el("div", { className: "card" }, fieldRows(d.header, { unset: false })));
  if (d.bytes) {
    const copy = el("button", { type: "button", className: "copy" }, "copy");
    copy.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(d.bytes);
        copy.textContent = "copied";
      } catch {
        said("the browser keeps the clipboard here: select the bytes instead", "bad");
      }
    });
    parts.push(el("h3", {}, d.port ? "payload bytes" : "encrypted bytes", el("span", { className: "faint" }, ` · ${d.bytes.length / 2}`), copy),
      el("code", { className: "hex" }, d.bytes.match(/.{1,2}/g).join(" ")));
  }
  $("packet-body").replaceChildren(...parts);
}

$("packet-close").addEventListener("click", () => $("packet-dialog").close());
$("packet-dialog").addEventListener("click", (e) => e.target === $("packet-dialog") && $("packet-dialog").close());
// A packet in a list opens on a click, but on its nodes, which open the
// node; and never from a window, so no window opens over another.
document.addEventListener("click", (e) => {
  const row = e.target.closest("[data-seq]");
  if (!row || e.target.closest("[data-node], dialog, a, button")) return;
  showPacket(Number(row.dataset.seq));
});

// The packet chosen with j and k, which enter opens.
let chosenSeq = null;

function drawPackets(freshAbove = Infinity) {
  const fresh = (p) => p.seq > freshAbove;
  const none = filterQuery().size || nodeAsked() === undefined ? "nothing matches" : "no packets yet";
  $("packets-rows").replaceChildren(...(packets.length
    ? packets.map((p) => packetRow(p, fresh(p)))
    : [el("tr", {}, el("td", { colSpan: 10, className: "empty" }, none))]));
  $("packets-lines").replaceChildren(...(packets.length
    ? packets.map((p) => logLine(p, fresh(p)))
    : [el("p", { className: "empty" }, none)]));
  drawFilterSaid();
}

function stepPacket(by) {
  if (!packets.length) return;
  const at = packets.findIndex((p) => p.seq === chosenSeq);
  const next = at < 0 ? 0 : Math.max(0, Math.min(packets.length - 1, at + by));
  chosenSeq = packets[next].seq;
  for (const row of document.querySelectorAll("#packets-rows tr.chosen")) row.classList.remove("chosen");
  const row = document.querySelector(`#packets-rows tr[data-seq="${chosenSeq}"]`);
  row?.classList.add("chosen");
  row?.scrollIntoView({ block: "nearest" });
}

// Grows whenever the log, or the status page's, is read anew, so an answer
// to the filters before is told apart and dropped.
let packetsAsked = 0;

// New ones on top, unless paused.
async function loadPackets() {
  if (!$("f-live").checked && packets.length) return;
  // A name that is no node's shows nothing, not everything.
  if (nodeAsked() === undefined) {
    packets = [];
    $("packets-more").hidden = true;
    return drawPackets();
  }
  const q = filterQuery();
  const newest = packets[0]?.seq;
  q.set("limit", "100");
  if (newest) q.set("after", newest);
  const asked = packetsAsked;
  const page = await api(`/packets?${q}`);
  // The filters changed while it was on its way: it answers the old ones.
  if (asked !== packetsAsked) return;
  if (!newest) $("packets-more").hidden = page.length < 100;
  packets = [...page, ...packets].slice(0, LOG_SHOWN);
  drawPackets(newest ?? Infinity);
}

function reloadPackets() {
  packetsAsked++;
  packets = [];
  chosenSeq = null;
  refresh("packets");
}
// What only our own node's packets have turns them on: from the radio,
// the apps or the panel, or our node asked for by name.
function reloadOurs() {
  const from = $("f-origin").value;
  const ours = ["local", "app", "panel"].includes(from) || (radio?.node && nodeAsked() === radio.node.num);
  if (ours && !$("f-ours").checked) setOurs(true);
  else reloadPackets();
}
for (const id of ["f-origin", "f-port", "f-channel"]) $(id).addEventListener("change", reloadOurs);
// The node box filters as it is typed, a moment after the last key.
let nodeTyping;
$("f-node").addEventListener("input", () => {
  clearTimeout(nodeTyping);
  nodeTyping = setTimeout(reloadOurs, 300);
});
$("f-node").addEventListener("keydown", (e) => e.key === "Enter" && e.target.blur());
$("f-live").addEventListener("change", () => ($("f-live").checked ? refresh("packets") : drawFilterSaid()));

// On a narrow screen the numbers past the first are a click away.
$("tf-more").addEventListener("click", () => {
  const open = $("tf-numbers").classList.toggle("open");
  $("tf-more").setAttribute("aria-expanded", String(open));
  // Its charts are drawn at the width they now have.
  if (open) refresh("stats");
});
// The charts follow the window's width.
let resizing;
addEventListener("resize", () => {
  clearTimeout(resizing);
  resizing = setTimeout(() => {
    if (current === "status") drawStatus();
    if (current === "radio") drawRadio();
    if (current === "traffic") refresh("stats");
  }, 200);
});

// The older ones come as the end of the log comes into sight, a page at a
// time, while there are more.
let readingOlder = false;
async function loadOlder() {
  const oldest = packets[packets.length - 1]?.seq;
  if (!oldest || readingOlder || $("packets-more").hidden) return;
  readingOlder = true;
  try {
    const q = filterQuery();
    q.set("limit", "100");
    q.set("before", oldest);
    const asked = packetsAsked;
    const page = await api(`/packets?${q}`);
    if (asked !== packetsAsked) return;
    packets.push(...page);
    $("packets-more").hidden = page.length < 100;
    drawPackets();
  } catch (e) {
    console.warn(e);
  } finally {
    readingOlder = false;
  }
  // Still in sight, with a page too short to push it away: one more.
  older.unobserve($("packets-more"));
  older.observe($("packets-more"));
}
const older = new IntersectionObserver((seen) => seen.some((s) => s.isIntersecting) && loadOlder(), { rootMargin: "0px 0px 300px 0px" });
older.observe($("packets-more"));

// --- Activity: what the splitter logged ---

let activity = [];
// The newest entry seen with the tab open: what came after is news.

// An entry on a line: when, how grave (said only when it is), what, and
// its fields after it, wrapping as they need.
function activityRow(a, fresh) {
  const time = new Date(a.at);
  const fields = a.fields.map((f) => el("span", { className: "field" }, el("span", { className: "k" }, `${f.key}=`), f.value));
  return el("div", { className: `entry ${a.level}${fresh ? " fresh" : ""}` },
    el("time", { title: time.toLocaleString() }, timeOf(a.at / 1000)),
    el("span", { className: "level" }, a.level === "info" ? "" : a.level),
    el("span", { className: "what" }, el("span", { className: "msg" }, a.message), ...fields));
}

function drawActivity(freshAbove = Infinity) {
  const find = $("a-find").value.trim().toLowerCase();
  const shown = find
    ? activity.filter((a) => [a.message, ...a.fields.map((f) => `${f.key}=${f.value}`)].join(" ").toLowerCase().includes(find))
    : activity;
  $("activity-rows").replaceChildren(...(shown.length
    ? shown.map((a) => activityRow(a, a.seq > freshAbove))
    : [el("p", { className: "empty" }, activity.length ? "nothing matches" : "nothing yet")]));
  $("a-said").replaceChildren(...joined(`${shown.length} shown`, !$("a-live").checked && el("span", { className: "warn" }, "paused")));
}

// New ones on top, unless paused; the tab counts the warnings and errors.
async function loadActivity() {
  if (!$("a-live").checked && activity.length) return;
  const q = new URLSearchParams({ limit: "1000" });
  const level = $("a-level").value;
  if (level) q.set("level", level);
  const newest = activity[0]?.seq;
  if (newest) q.set("after", newest);
  const page = await api(`/activity?${q}`);
  activity = [...page, ...activity].slice(0, 1000);
  drawActivity(newest ?? Infinity);
  drawStatus();
}

$("a-level").addEventListener("change", () => ((activity = []), refresh("activity")));
$("a-find").addEventListener("input", () => drawActivity());
$("a-live").addEventListener("change", () => ($("a-live").checked ? refresh("activity") : drawActivity()));

// --- Stats ---

let stats = null;

async function loadStats() {
  stats = await api("/stats");
  const c = stats.counts;
  const sent = stats.apps.reduce((n, a) => n + a.sent, 0);
  const acked = stats.apps.reduce((n, a) => n + a.acked, 0);
  const num = (v, k, title) => el("div", { title }, el("div", { className: "big" }, v), el("div", { className: "dim" }, k));
  $("tf-title").textContent = `since ${hm(stats.since)}`;
  $("tf-legend").replaceChildren(legend());
  $("tf-figures").replaceChildren(
    num(c.heard.toLocaleString(), "heard", bytes(c.bytes_in)),
    num((c.apps + c.panel).toLocaleString(), "sent", `${c.apps} by the apps · ${c.panel} by the panel · ${bytes(c.bytes_out)}`),
    num(sent ? `${Math.round((acked / sent) * 100)}%` : "—", "acked", sent ? `${acked} of ${sent}` : "nothing sent by the apps"),
    num(String(stats.nodes_heard), "nodes"));
  const hourLabel = (b) => new Date(b.start * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  $("stats-hourly").replaceChildren(columns(stats.hourly, hourLabel, { W: chartWidth("stats-hourly"), H: 40, every: 6 }));

  // Ports: the first five; channels: a line.
  const PORTS_SHOWN = 5;
  const restPorts = stats.ports.slice(PORTS_SHOWN);
  $("stats-ports").replaceChildren(...(stats.ports.length
    ? [barList(stats.ports.slice(0, PORTS_SHOWN).map((p) => ({ label: p.port.replace(/_APP$/, ""), heard: p.heard, sent: p.sent }))),
      restPorts.length ? el("p", { className: "faint chart-note", title: restPorts.map((p) => `${p.port} ${p.heard + p.sent}`).join("\n") },
        `and ${restPorts.length} more, ${restPorts.reduce((n, p) => n + p.heard + p.sent, 0)} packets`) : ""]
    : [el("p", { className: "faint" }, "nothing yet")]));
  $("stats-channels").replaceChildren(...(stats.channels.length
    ? joined(...stats.channels.map((ch) => [el("span", { className: "faint" }, `${ch.channel} `), channelName(ch.channel), ` ${ch.heard + ch.sent}`]))
    : []));

  // Hops: a bar each, direct to 7+, unknown last when there are any.
  const hops = stats.hops.map((n, i) => ({ label: i === 0 ? "d" : i === 7 ? "7+" : String(i), heard: n, sent: 0 }));
  if (stats.hops_unknown) hops.push({ label: "?", heard: stats.hops_unknown, sent: 0 });
  $("stats-hops").replaceChildren(columns(hops, (b) => b.label, { W: chartWidth("stats-hops"), H: 32, every: 1, single: true }));
  const sig = stats.signal;
  const range = (min, avg, max, digits, unit) => `${avg.toFixed(digits)} ${unit} (${min.toFixed(digits)}…${max.toFixed(digits)})`;
  $("stats-signal").replaceChildren(...kv([
    ["direct", sig.snr_avg == null ? `${sig.direct} heard`
      : el("span", { title: `${sig.direct} heard direct` }, joined(range(sig.snr_min, sig.snr_avg, sig.snr_max, 1, "dB"),
        sig.rssi_avg != null ? `${sig.rssi_avg.toFixed(0)} dBm` : null))],
    ["to us", `${stats.direct} · ${stats.broadcast} to all`],
    ["other", el("span", { title: "by mqtt · not ours to decrypt · pki" }, `${stats.via_mqtt} mqtt · ${stats.encrypted} enc · ${stats.pki} pki`)],
  ]));

  // The most heard, and what the apps sent in a line.
  $("stats-nodes").replaceChildren(...(stats.nodes.length ? stats.nodes.slice(0, 4).map((n) => {
    const node = nodes.get(n.num);
    const seen = [n.last_snr == null ? null : `${n.last_snr.toFixed(1)} dB`, `last ${ago(Math.floor(n.last_at / 1000))}`].filter(Boolean).join(" · ");
    return el("div", { className: "line-row", title: seen },
      avatar(n.num, node?.short_name, node?.long_name),
      el("span", { className: "name" }, node?.long_name || hexId(n.num)),
      el("span", { className: "dim" }, String(n.packets)));
  }) : [el("p", { className: "faint" }, "nobody heard yet")]));
  const naks = stats.naks.reduce((n, r) => n + r.count, 0), refused = stats.refused.reduce((n, r) => n + r.count, 0);
  $("stats-apps").replaceChildren(...(sent
    ? [el("span", { className: "faint" }, "apps "), ...joined(`${sent} sent`, el("span", { className: "ok" }, `${acked} acked`),
      naks ? el("span", { className: "bad", title: stats.naks.map((r) => `${r.reason} ${r.count}`).join("\n") }, `${naks} nak`) : null,
      refused ? el("span", { className: "warn", title: stats.refused.map((r) => `${r.reason} ${r.count}`).join("\n") }, `${refused} refused`) : null)]
    : [el("span", { className: "faint" }, "the apps sent nothing yet")]));
  // The log's port filter offers what has been seen.
  const pick = $("f-port");
  const chosen = pick.value;
  pick.replaceChildren(el("option", { value: "" }, "any"),
    ...stats.ports.map((p) => el("option", { value: p.port }, p.port)));
  pick.value = chosen;
  drawChannels();
  drawStatus();
}

// Of the packets heard straight, how strong: lowest, average and highest.
// --- A node's traceroutes ---

// Read as the route goes, ALI → 11.5 dB → BOB: each leg's SNR, how well a
// node heard the one before, between the two it joins. Hops and legs keep
// one width, so routes one over another line up. Across where there is
// room; on phones, down, the way back beside the way there.
function hopChip(hop) {
  if (hop.num == null) return el("span", { className: "avatar unknown", title: "a node that did not say who it is" }, "?");
  const n = nodes.get(hop.num);
  return avatar(hop.num, n?.short_name, n?.long_name);
}

const legSnr = (snr) => (snr == null ? "?" : `${snr.toFixed(1)} dB`);

function across(hops, cut) {
  return el("div", { className: "path" },
    ...hops.flatMap((h, i) => (i ? [el("span", { className: "leg" }, el("i", {}, "→"), el("span", {}, legSnr(h.snr)), el("i", {}, "→")), hopChip(h)] : [hopChip(h)])),
    cut ? el("span", { className: "leg cut", title: "the way back did not get back whole" }, el("i", {}, "→"), el("span", {}, "…")) : "");
}

function down(title, hops, cut) {
  const name = (h) => (h.num == null ? "unknown" : nodes.get(h.num)?.long_name || hexId(h.num));
  return el("div", { className: "down" }, el("div", { className: "faint" }, title),
    ...hops.flatMap((h, i) => [
      i ? el("div", { className: "down-leg" }, el("i", {}, "↓"), ` ${legSnr(h.snr)}`) : "",
      el("div", { className: "down-stop" }, hopChip(h), el("span", { className: "clip" }, name(h))),
    ]),
    cut ? el("div", { className: "down-leg faint" }, el("i", {}, "↓"), " …") : "");
}

// The radio asked it: the way there and back. Somebody traced the radio:
// the way there alone, ending in the radio.
function traceRow(t) {
  const asked = t.kind !== "request";
  return el("div", { className: "trace" },
    el("div", { className: "trace-head" },
      el("time", { title: new Date(t.at).toLocaleString() }, ago(Math.floor(t.at / 1000))),
      t.via_mqtt ? el("span", { className: "faint" }, "by mqtt") : ""),
    el("div", { className: "across" }, across(t.towards), asked ? across(t.back, !t.back_complete) : ""),
    el("div", { className: "downs" }, down("there", t.towards), asked ? down("back", t.back, !t.back_complete) : ""));
}

// --- Database ---

function bytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / 1024 / 1024).toFixed(1)} MiB`;
}

let db = null;

async function loadDatabase() {
  db = await api("/database");
  drawStatus();
  $("database-figures").replaceChildren(
    figure(bytes(db.size), db.free ? `${bytes(db.free)} to give back` : "size"),
    figure(String(db.messages), "messages"),
    figure(String(db.clients), "apps remembered"));
  const kept = db.messages ? `messages from ${clock(db.oldest_message)} to ${clock(db.newest_message)}` : "no messages kept";
  $("database-span").textContent = db.hours ? `${kept} · ${db.hours.toLocaleString()} hours of charts since ${clock(db.first_hour)}` : kept;
}

// --- Doing things ---

const DOINGS = {
  resync: () => act("POST", "/radio/resync", "reading its configuration again"),
  time: () => act("POST", "/radio/time", "the splitter's time sent; the next packet tells its clock"),
  reboot: () => confirm("Reboot the radio? Every app loses it until it is back, in a few seconds.") &&
    act("POST", "/radio/reboot", "it reboots in 2 s; the splitter reconnects on its own"),
  "reset-nodes": () => prompt("This empties the radio's node database (favourites stay). Type reset to go on.") === "reset" &&
    act("POST", "/nodes/reset", "its node database is emptied; it fills up again as nodes are heard"),
  vacuum: () => act("POST", "/database/vacuum", (db) => `done, ${bytes(db.size)} now`).then((ok) => ok && refresh("database")),
  "delete-older": () => {
    const days = Number($("older-days").value);
    if (!(days >= 1)) return said("✗ give the days, 1 or more", "bad");
    return confirm(`Delete the messages older than ${days} days? The apps that were away will not get them.`) &&
      act("DELETE", `/messages?older_than_days=${days}`, (r) => `${r.deleted} deleted`).then((ok) => ok && reloadMessages());
  },
  "delete-all": () => confirm("Delete every message kept? The apps that were away will not get them.") &&
    act("DELETE", "/messages", (r) => `${r.deleted} deleted`).then((ok) => ok && reloadMessages()),
};

for (const button of document.querySelectorAll("[data-do]")) {
  button.addEventListener("click", async () => {
    button.disabled = true;
    try {
      await DOINGS[button.dataset.do]();
    } finally {
      button.disabled = false;
    }
  });
}

// After deleting, what is shown is read whole again.
function reloadMessages() {
  refresh("messages");
  refresh("database");
}

// --- Status: everything at a glance ---

// As many as fit a phone's glance; on a desk the list has its own scroll.
const statusPackets = () => (wide() ? 100 : 12);
let preview = [];

// Whether the live traffic shows what our own node sends (its telemetry,
// what the apps send through it...): not unless asked, kept in this browser.
// The same in status and in the traffic log: one switch moves both.
const ours = { get: () => localStorage.getItem("tasticsplitter.ours") === "yes" };
$("st-ours").checked = $("f-ours").checked = ours.get();
function setOurs(on) {
  $("st-ours").checked = $("f-ours").checked = on;
  try {
    if (on) localStorage.setItem("tasticsplitter.ours", "yes");
    else localStorage.removeItem("tasticsplitter.ours");
  } catch {}
  // Both lists start again, whichever is shown: the other reads itself
  // anew with the switch as it is when it is shown.
  packetsAsked++;
  preview = [];
  packets = [];
  chosenSeq = null;
  if (current === "status") refresh("preview");
  if (current === "traffic") refresh("packets");
}
for (const id of ["st-ours", "f-ours"]) $(id).addEventListener("change", () => setOurs($(id).checked));

async function loadPreview() {
  const newest = preview[0]?.seq;
  const q = new URLSearchParams({ limit: String(statusPackets()) });
  if (newest) q.set("after", newest);
  if (!$("st-ours").checked && radio?.node) q.set("not_from", hexId(radio.node.num));
  const asked = packetsAsked;
  const page = await api(`/packets?${q}`);
  if (asked !== packetsAsked) return;
  preview = [...page, ...preview].slice(0, statusPackets());
  $("st-packets").replaceChildren(...(preview.length
    ? preview.map((p) => packetRow(p, newest != null && p.seq > newest))
    : [el("tr", {}, el("td", { colSpan: 10, className: "empty" }, "nothing heard yet"))]));
}

const kv = (rows) => rows.filter(Boolean).flatMap(([k, v]) => [el("dt", {}, k), el("dd", {}, v)]);
const line = (...cells) => el("div", { className: "line-row" }, ...cells);

// The first lines of a long list, and one more that says how many are left
// out and on which page they all are.
function fewOf(lines, most, page, n = "n") {
  if (lines.length <= most) return lines;
  const shown = lines.slice(0, most - 1);
  shown.push(el("a", { className: "line-row more-lines", href: `#${page}`, onclick: (e) => (e.preventDefault(), show(page)) },
    el("span", { className: `faint ${n}` }, "…"), el("span", { className: "name" }, `${lines.length - shown.length} more`),
    el("span", { className: "dim" }, `on the ${page} page`)));
  return shown;
}

function drawStatus() {
  if (current !== "status") return;
  const node = radio?.node;
  const [label, tone] = STATES[radio?.state] || [radio?.state ?? "…", ""];
  const lastDevice = health?.device?.[health.device.length - 1];
  const lastStats = health?.local_stats?.[health.local_stats.length - 1];
  const q = radio?.queue;
  $("st-radio").replaceChildren(...kv([
    ["link", [el("span", { className: tone }, label.replace(/^\S+ /, "")), radio ? ` · ${radio.backend}` : ""]],
    radio?.state === "waiting" ? ["why", el("span", { className: "bad" }, radio.last_error || "—")] : null,
    radio?.state === "waiting" && radio.next_attempt ? ["next try", inSecs(radio.next_attempt)] : null,
    radio?.up_since ? ["since", `${hm(radio.up_since)} · ${radio.losses === 1 ? "lost once" : `lost ${radio.losses} times`}`] : null,
    ["hardware", node ? `${node.hw_model || "unknown"} · fw ${node.firmware || "?"}` : "—"],
    ["lora", [radio?.region, radio?.preset].filter(Boolean).join(" · ") || "—"],
    ["tx queue", q?.max ? `${q.free} / ${q.max} free${q.waiting ? ` · ${q.waiting} waiting` : ""}` : "—"],
    lastDevice?.battery != null ? ["battery", lastDevice.battery > 100 ? "powered" : `${lastDevice.battery} %${lastDevice.voltage ? ` · ${lastDevice.voltage.toFixed(2)} V` : ""}`] : null,
    (lastDevice ?? lastStats)?.channel_utilization != null
      ? ["channel", `${(lastDevice ?? lastStats).channel_utilization.toFixed(1)} % · air tx ${((lastDevice ?? lastStats).air_util_tx ?? 0).toFixed(1)} %`] : null,
  ]));
  $("st-channels").replaceChildren(...(radio?.channels?.length ? radio.channels.map((c) => {
    const [enc, etone] = ENCRYPTIONS[c.encryption] || [c.encryption, ""];
    const mqtt = c.uplink || c.downlink ? ` · mqtt ${c.uplink ? "↑" : ""}${c.downlink ? "↓" : ""}` : "";
    return line(el("span", { className: "faint n" }, String(c.index)), el("span", { className: "name", title: c.name }, c.name),
      el("span", { className: etone === "ok" ? "dim" : etone }, `${c.encryption === "key" ? "own key" : c.encryption === "default" ? "default key" : enc}${mqtt}`));
  }) : [el("p", { className: "faint" }, "not known yet")]));
  const util = (health?.device?.length ? health.device : health?.local_stats ?? []).filter((s) => s.channel_utilization != null);
  const utilPoints = util.map((s) => ({ at: s.at, v: s.channel_utilization }));
  $("st-util").replaceChildren(dayHas("util")
    ? dayBars("util", utilPoints, { unit: " %", W: chartWidth("st-util") })
    : util.length
    ? hourBars(utilPoints, { unit: " %", W: chartWidth("st-util") })
    : el("p", { className: "faint" }, "the radio has not reported it yet"));

  if (stats) {
    const c = stats.counts;
    const sent = stats.apps.reduce((n, a) => n + a.sent, 0);
    const acked = stats.apps.reduce((n, a) => n + a.acked, 0);
    $("st-traffic-title").textContent = `traffic · since ${hm(stats.since)}`;
    const figure = (v, k) => el("div", {}, el("div", { className: "big" }, v), el("div", { className: "dim" }, k));
    $("st-figures").replaceChildren(
      figure(c.heard.toLocaleString(), "heard"),
      figure(String(c.apps), "sent by apps"),
      figure(sent ? `${Math.round((acked / sent) * 100)} %` : "—", "acked"),
      figure(stats.signal.snr_avg == null ? "—" : `${stats.signal.snr_avg.toFixed(1)} dB`, "avg snr, direct"));
    const hourLabel = (b) => new Date(b.start * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
    $("st-hourly").replaceChildren(legend(), columns(stats.hourly, hourLabel, { W: chartWidth("st-hourly"), H: 64, every: 6 }));
    $("st-ports").replaceChildren(stats.ports.length
      ? barList(stats.ports.slice(0, 5).map((p) => ({ label: p.port, heard: p.heard, sent: p.sent })))
      : el("p", { className: "faint" }, "nothing yet"));
    const thisHour = stats.hourly[stats.hourly.length - 1];
    $("st-rate").textContent = thisHour ? `● ${thisHour.heard + thisHour.sent} this hour` : "";
  }

  const appLines = apps.flatMap((app) => {
    if (app.connections.length) {
      return app.connections.map((conn) => line(el("span", { className: "ok n4" }, String(app.port)),
        el("span", { className: "grow" }, conn.peer, el("span", { className: "dim" }, ` · ${since(conn.connected_at)}${conn.ready ? "" : " · handshaking"}`))));
    }
    return line(el("span", { className: "faint n4" }, String(app.port)),
      el("span", { className: "grow dim" }, "nobody", app.missed ? el("span", { className: "warn" }, ` · ${app.missed} waiting`) : ""));
  });
  $("st-apps").replaceChildren(...(appLines.length ? fewOf(appLines, 5, "splitter", "n4") : [el("p", { className: "faint" }, "…")]));

  const others = nodeList.filter((n) => !n.local);
  const hourAgo = now() - 3600;
  const recent = others.filter((n) => n.last_heard && n.last_heard > hourAgo);
  $("st-mesh").replaceChildren(...kv([
    ["nodes", `${others.length} known`],
    ["last hour", `${recent.length} heard · ${recent.filter((n) => n.hops_away === 0).length} direct`],
    ["via mqtt", String(others.filter((n) => n.via_mqtt).length)],
    db ? ["kept", `${db.messages} messages · ${bytes(db.size)}`] : null,
  ]));

  const ACTIVITY_SHOWN = 10;
  $("st-activity").replaceChildren(...(activity.length ? activity.slice(0, ACTIVITY_SHOWN).map((a) =>
    line(el("time", { className: "faint", title: new Date(a.at).toLocaleString() }, hm(a.at / 1000)),
      el("span", {
        className: `grow clip ${a.level === "error" ? "bad" : a.level === "warn" ? "warn" : ""}`,
        title: [a.message, ...a.fields.map((f) => `${f.key}=${f.value}`)].join("\n"),
      }, a.message, ...a.fields.slice(0, 3).map((f) => el("span", { className: "kv-inline" }, ` ${f.key}=`, el("span", {}, f.value))))))
    : [el("p", { className: "faint" }, "nothing yet")]));
}

// --- Keeping it current ---

const LOADERS = {
  radio: loadRadio, clients: loadApps, nodes: loadNodes, messages: loadMessages, database: loadDatabase,
  packets: loadPackets, stats: loadStats, health: loadHealth, config: loadConfig,
  activity: loadActivity, preview: loadPreview,
};
// What each section needs read when it is shown, beyond what is always kept current.
const SHOWN = {
  status: ["health", "stats", "preview"], radio: ["health", "stats", "config"],
  traffic: ["stats", "packets"], splitter: ["activity"],
};
function refreshShown() {
  for (const kind of SHOWN[current] || []) refresh(kind);
}
const pending = new Map();

// Draw a kind again, at most once per REDRAW_MS: a burst of changes is
// one more read, after the first.
function refresh(kind) {
  if (pending.has(kind)) {
    pending.get(kind).again = true;
    return;
  }
  const entry = { again: false };
  pending.set(kind, entry);
  LOADERS[kind]().catch((e) => console.warn(e)).finally(() => {
    setTimeout(() => {
      pending.delete(kind);
      if (entry.again) refresh(kind);
    }, REDRAW_MS);
  });
}

function refreshAll() {
  // Names and channels first: the rest shows them.
  Promise.all([loadNodes(), loadRadio()]).catch(() => {}).finally(() => {
    for (const kind of ["clients", "messages", "database", "stats"]) refresh(kind);
    packetsAsked++;
    packets = [];
    preview = [];
    activity = [];
    refresh("activity");
    refreshShown();
  });
}

function live() {
  const events = new EventSource(`${API}/events`);
  events.onopen = () => ($("live-tag").hidden = true);
  // The browser tries again by itself; the page says it meanwhile.
  events.onerror = () => ($("live-tag").hidden = false);
  events.addEventListener("resync", refreshAll);
  events.addEventListener("radio", () => {
    refresh("radio");
    if (current === "radio") refresh("config");
  });
  events.addEventListener("clients", () => refresh("clients"));
  events.addEventListener("nodes", () => refresh("nodes"));
  events.addEventListener("packet", () => {
    if (current === "traffic") refresh("packets");
    if (current === "status") refresh("preview");
    if (current === "status" || current === "traffic" || current === "radio") refresh("stats");
    if (current === "status" || current === "radio") refresh("health");
  });
  events.addEventListener("activity", () => refresh("activity"));
  events.addEventListener("message", () => {
    refresh("messages");
    refresh("database");
    // What each app missed moves with every message.
    refresh("clients");
  });
}

show(location.hash.slice(1));
live();
// The radio's clock goes on between packets.
setInterval(() => {
  if (current === "radio" && radio?.clock?.ahead != null && $("rd-clock")) $("rd-clock").textContent = radioTime();
}, 1000);
// Relative times ("3m ago") get old: draw again now and then.
setInterval(() => {
  refresh("radio");
  if (current === "splitter") refresh("clients");
  if (current === "nodes") drawNodes();
  if (current === "status" || current === "traffic") refresh("stats");
  if (current === "chat") drawChats();
}, 15000);
