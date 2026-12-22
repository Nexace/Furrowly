"use strict";

const tauri = window.__TAURI__;
const invoke = (cmd, args) => tauri.core.invoke(cmd, args);
const rpc = (method, params = {}) => invoke("rpc_call", { method, params });

const state = {
  view: "search",
  mode: "hybrid",
  capabilities: new Set(),
  lastQuery: "",
  lastPageUrl: null,
  pins: new Set(),
  seenMonitorEvents: new Set(),
  monitorPollerStarted: false,
  tokenVisible: false,
  tokenValue: "",
};

const VIEW_KEYS = ["search", "reader", "index", "monitors", "datasets", "dashboard", "settings"];

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === null || v === undefined || v === false) continue;
    if (k === "class") node.className = v;
    else if (k === "text") node.textContent = String(v);
    else if (k === "dataset") Object.assign(node.dataset, v);
    else if (k.startsWith("on") && typeof v === "function") node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v === true ? "" : String(v));
  }
  for (const child of Array.isArray(children) ? children : [children]) {
    if (child === null || child === undefined || child === false) continue;
    node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
  }
  return node;
}

function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function safeHttpUrl(raw) {
  try {
    const u = new URL(raw);
    return u.protocol === "http:" || u.protocol === "https:" ? u.href : null;
  } catch {
    return null;
  }
}

function openExternal(raw) {
  const href = safeHttpUrl(raw);
  if (!href) return;
  if (tauri?.opener?.openUrl) {
    tauri.opener.openUrl(href).catch(() => {});
  }
}

function fmtBytes(bytes) {
  const n = Number(bytes || 0);
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

function fmtTime(unixSec) {
  if (!unixSec) return "—";
  const d = new Date(Number(unixSec) * 1000);
  return Number.isNaN(d.getTime()) ? "—" : d.toLocaleString();
}

function showBanner(msg) {
  const b = document.getElementById("banner");
  if (!msg) {
    b.hidden = true;
    b.textContent = "";
    return;
  }
  b.textContent = msg;
  b.hidden = false;
}

function setSettingsNotice(msg, ok = false) {
  const n = document.getElementById("settings-status");
  if (!msg) {
    n.hidden = true;
    n.textContent = "";
    return;
  }
  n.className = ok ? "notice ok" : "notice";
  n.textContent = msg;
  n.hidden = false;
}

function switchView(view) {
  if (!VIEW_KEYS.includes(view)) return;
  state.view = view;
  for (const key of VIEW_KEYS) {
    document.getElementById(`view-${key}`).hidden = key !== view;
  }
  for (const btn of document.querySelectorAll(".nav-btn")) {
    if (btn.dataset.view === view) btn.setAttribute("aria-current", "page");
    else btn.removeAttribute("aria-current");
  }
  showBanner("");
  if (view === "index") loadIndex();
  else if (view === "monitors") loadMonitors();
  else if (view === "datasets") loadDatasets();
  else if (view === "dashboard") loadDashboard();
  else if (view === "settings") loadSettings();
}

async function checkCore() {
  const pill = document.getElementById("conn-pill");
  try {
    const status = await invoke("core_status");
    if (status.connected) {
      state.capabilities = new Set(status.capabilities || []);
      pill.textContent = status.managed ? "Core running" : "Connected";
      pill.className = "conn-pill ok";
      showBanner("");
      await refreshPins();
      if (!state.monitorPollerStarted) {
        state.monitorPollerStarted = true;
        pollMonitorAlerts(true);
        setInterval(() => pollMonitorAlerts(false), 60_000);
      }
    } else {
      pill.textContent = "Disconnected";
      pill.className = "conn-pill err";
      showBanner(status.error || "Could not connect to the Furrowly core.");
    }
  } catch (err) {
    pill.textContent = "Error";
    pill.className = "conn-pill err";
    showBanner(String(err));
  }
}

async function refreshPins() {
  try {
    const pins = await rpc("pins.list", {});
    state.pins = new Set(Array.isArray(pins) ? pins.map((p) => p.url) : []);
  } catch {
    // Non-fatal.
  }
}

// --- Safe Markdown Renderer (DOM-only, zero innerHTML) ---

function appendInline(parent, text) {
  const pattern = /(\[[^\]]+\]\([^)\s]+\)|`[^`]+`|\*\*[^*]+\*\*)/g;
  let last = 0;
  let m;
  while ((m = pattern.exec(text)) !== null) {
    if (m.index > last) parent.appendChild(document.createTextNode(text.slice(last, m.index)));
    const tok = m[0];
    if (tok.startsWith("[")) {
      const split = tok.indexOf("](");
      const label = tok.slice(1, split);
      const url = safeHttpUrl(tok.slice(split + 2, -1));
      if (url) {
        parent.appendChild(
          el("a", { href: url, text: label, onclick: (e) => { e.preventDefault(); openExternal(url); } })
        );
      } else {
        parent.appendChild(document.createTextNode(label));
      }
    } else if (tok.startsWith("`")) {
      parent.appendChild(el("code", { text: tok.slice(1, -1) }));
    } else if (tok.startsWith("**")) {
      parent.appendChild(el("strong", { text: tok.slice(2, -2) }));
    }
    last = pattern.lastIndex;
  }
  if (last < text.length) parent.appendChild(document.createTextNode(text.slice(last)));
}

function renderMarkdownSafe(container, markdown) {
  clear(container);
  const lines = String(markdown || "").replace(/\r\n/g, "\n").split("\n");
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (line.startsWith("```")) {
      const codeLines = [];
      i++;
      while (i < lines.length && !lines[i].startsWith("```")) {
        codeLines.push(lines[i]);
        i++;
      }
      i++;
      container.appendChild(el("pre", { dir: "ltr" }, [el("code", { text: codeLines.join("\n") })]));
      continue;
    }
    const heading = line.match(/^(#{1,4})\s+(.*)$/);
    if (heading) {
      const level = heading[1].length;
      const h = el(`h${Math.min(level + 1, 4)}`, { dir: "auto" });
      appendInline(h, heading[2]);
      container.appendChild(h);
      i++;
      continue;
    }
    if (line.startsWith("|") && i + 1 < lines.length && /^\s*\|?[\s:|-]+\|/.test(lines[i + 1])) {
      const parseRow = (r) => r.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());
      const headers = parseRow(line);
      i += 2;
      const thead = el("thead", {}, [el("tr", {}, headers.map((h) => el("th", { text: h, dir: "auto" })))]);
      const tbody = el("tbody");
      while (i < lines.length && lines[i].startsWith("|")) {
        const cells = parseRow(lines[i]);
        tbody.appendChild(el("tr", {}, cells.map((c) => el("td", { text: c, dir: "auto" }))));
        i++;
      }
      container.appendChild(el("div", { class: "table-scroll" }, [el("table", {}, [thead, tbody])]));
      continue;
    }
    if (line.startsWith("> ")) {
      const bq = el("blockquote", { dir: "auto" });
      appendInline(bq, line.slice(2));
      container.appendChild(bq);
      i++;
      continue;
    }
    if (/^\s*[-*]\s+/.test(line)) {
      const ul = el("ul", { dir: "auto" });
      while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
        const li = el("li");
        appendInline(li, lines[i].replace(/^\s*[-*]\s+/, ""));
        ul.appendChild(li);
        i++;
      }
      container.appendChild(ul);
      continue;
    }
    if (line.trim() === "") {
      i++;
      continue;
    }
    const p = el("p", { dir: "auto" });
    appendInline(p, line);
    container.appendChild(p);
    i++;
  }
}

// --- Search ---

async function runSearch(e) {
  if (e) e.preventDefault();
  const q = document.getElementById("search-input").value.trim();
  if (!q) return;
  state.lastQuery = q;
  showBanner("");
  const resultsEl = document.getElementById("search-results");
  const noticesEl = document.getElementById("search-notices");
  clear(resultsEl);
  clear(noticesEl);
  resultsEl.appendChild(el("li", { class: "muted", text: "Searching…" }));
  try {
    const res = await rpc("search", { query: q, mode: state.mode, limit: 20, record_history: true });
    clear(resultsEl);
    for (const notice of res.notices || []) {
      noticesEl.appendChild(el("div", { class: "notice", text: notice, dir: "auto" }));
    }
    const items = res.results || [];
    if (items.length === 0) {
      resultsEl.appendChild(el("li", { class: "muted", text: "No results found." }));
      return;
    }
    for (const item of items) {
      const pinned = state.pins.has(item.url);
      const originLabel =
        item.origin?.kind === "live"
          ? `Web · ${item.origin.provider || "live"}`
          : item.origin?.kind === "both"
          ? `Local + ${item.origin.provider || "web"}`
          : "Local";
      const badgeClass = item.origin?.kind === "local" ? "badge" : "badge live";
      const pinBtn = el("button", {
        type: "button",
        text: pinned ? "Unpin" : "Pin",
        "aria-pressed": pinned ? "true" : "false",
        onclick: async () => {
          try {
            if (state.pins.has(item.url)) {
              await rpc("pins.remove", { url: item.url });
              state.pins.delete(item.url);
              pinBtn.textContent = "Pin";
              pinBtn.setAttribute("aria-pressed", "false");
            } else {
              await rpc("pins.add", { url: item.url });
              state.pins.add(item.url);
              pinBtn.textContent = "Unpin";
              pinBtn.setAttribute("aria-pressed", "true");
            }
          } catch (err) {
            showBanner(String(err));
          }
        },
      });
      const upBtn = el("button", {
        type: "button",
        text: "Helpful",
        "aria-pressed": item.vote === "up" ? "true" : "false",
        onclick: async () => {
          try {
            await rpc("feedback.set", { query: q, url: item.url, vote: "up" });
            upBtn.setAttribute("aria-pressed", "true");
          } catch (err) {
            showBanner(String(err));
          }
        },
      });
      const downBtn = el("button", {
        type: "button",
        text: "Hide",
        "aria-pressed": item.vote === "down" ? "true" : "false",
        onclick: async () => {
          try {
            await rpc("feedback.set", { query: q, url: item.url, vote: "down" });
            downBtn.setAttribute("aria-pressed", "true");
          } catch (err) {
            showBanner(String(err));
          }
        },
      });

      resultsEl.appendChild(
        el("li", { class: "result" }, [
          el("div", { class: "result-title", dir: "auto", text: item.title || item.url }),
          el("div", { class: "result-url" }, [
            el("span", { class: badgeClass, text: originLabel }),
            el("span", { text: item.url }),
          ]),
          item.snippet ? el("p", { class: "result-snippet", dir: "auto", text: item.snippet }) : null,
          el("div", { class: "row-actions" }, [
            el("button", { type: "button", text: "Open in Reader", onclick: () => openReader(item.url, false) }),
            el("button", { type: "button", text: "Open in browser", onclick: () => openExternal(item.url) }),
            pinBtn,
            upBtn,
            downBtn,
          ]),
        ])
      );
    }
  } catch (err) {
    clear(resultsEl);
    showBanner(String(err));
  }
}

// --- Reader ---

async function openReader(url, cacheOnly = false) {
  switchView("reader");
  state.lastPageUrl = url;
  const meta = document.getElementById("reader-meta");
  const body = document.getElementById("reader-body");
  const actions = document.getElementById("reader-actions");
  clear(actions);
  meta.textContent = `Loading ${url}…`;
  clear(body);
  try {
    const page = await rpc("page.get", { url, cache_only: cacheOnly, index: true, format: "markdown" });
    document.getElementById("heading-reader").textContent = page.title || "Reader";
    meta.textContent = `${page.url} · ${page.source === "cache" ? "Saved copy" : "Fetched live"} · ${fmtTime(page.fetched_at)}${page.truncated ? " · Truncated" : ""}`;
    renderMarkdownSafe(body, page.markdown || "");
    const pinned = state.pins.has(page.url);
    actions.appendChild(el("button", { type: "button", text: "Re-index", onclick: () => openReader(page.url, false) }));
    actions.appendChild(el("button", { type: "button", text: "Open in browser", onclick: () => openExternal(page.url) }));
    const pinBtn = el("button", {
      type: "button",
      text: pinned ? "Unpin" : "Pin",
      onclick: async () => {
        try {
          if (state.pins.has(page.url)) {
            await rpc("pins.remove", { url: page.url });
            state.pins.delete(page.url);
            pinBtn.textContent = "Pin";
          } else {
            await rpc("pins.add", { url: page.url });
            state.pins.add(page.url);
            pinBtn.textContent = "Unpin";
          }
        } catch (err) {
          showBanner(String(err));
        }
      },
    });
    actions.appendChild(pinBtn);
  } catch (err) {
    meta.textContent = "";
    body.appendChild(el("p", { class: "muted", text: String(err) }));
  }
}

// --- Index Library ---

async function loadIndex() {
  const summary = document.getElementById("index-summary");
  const list = document.getElementById("index-domains");
  clear(list);
  summary.textContent = "Loading…";
  try {
    const [status, domains] = await Promise.all([
      rpc("index.status", {}),
      rpc("index.domains", { limit: 100, offset: 0 }),
    ]);
    summary.textContent = `${status.documents} pages · ${status.passages} passages · ${fmtBytes(status.db_bytes)} / ${fmtBytes(status.budget_bytes)}`;
    const rows = Array.isArray(domains) ? domains : [];
    if (rows.length === 0) {
      list.appendChild(el("div", { class: "muted", text: "Your index is empty." }));
      return;
    }
    for (const d of rows) {
      const sub = el("div", { class: "page-sublist", hidden: true });
      let loaded = false;
      const expandBtn = el("button", {
        type: "button",
        text: "Show pages",
        onclick: async () => {
          sub.hidden = !sub.hidden;
          expandBtn.textContent = sub.hidden ? "Show pages" : "Hide pages";
          if (!sub.hidden && !loaded) {
            loaded = true;
            await loadDomainPages(d.domain, sub);
          }
        },
      });
      list.appendChild(
        el("div", { class: "card" }, [
          el("div", { class: "card-title", text: d.domain }),
          el("div", { class: "meta", text: `${d.documents} pages · ${fmtBytes(d.bytes)} · Last fetched ${fmtTime(d.last_fetched)}` }),
          el("div", { class: "row-actions" }, [
            expandBtn,
            el("button", {
              type: "button",
              class: "danger",
              text: "Remove site",
              onclick: async () => {
                if (!confirm(`Remove all indexed pages for ${d.domain}?`)) return;
                try {
                  await rpc("index.clear", { scope: "domain", domain: d.domain });
                  loadIndex();
                } catch (err) {
                  showBanner(String(err));
                }
              },
            }),
          ]),
          sub,
        ])
      );
    }
  } catch (err) {
    summary.textContent = "";
    showBanner(String(err));
  }
}

async function loadDomainPages(host, container) {
  clear(container);
  container.appendChild(el("div", { class: "muted", text: "Loading pages…" }));
  try {
    const res = await rpc("index.pages", { host, limit: 50, offset: 0 });
    clear(container);
    const pages = res?.pages || [];
    if (pages.length === 0) {
      container.appendChild(el("div", { class: "muted", text: "No pages returned for this site." }));
      return;
    }
    for (const p of pages) {
      const pinBtn = el("button", {
        type: "button",
        text: p.pinned ? "Unpin" : "Pin",
        onclick: async () => {
          try {
            if (p.pinned) {
              await rpc("pins.remove", { url: p.url });
              p.pinned = false;
              state.pins.delete(p.url);
              pinBtn.textContent = "Pin";
            } else {
              await rpc("pins.add", { url: p.url });
              p.pinned = true;
              state.pins.add(p.url);
              pinBtn.textContent = "Unpin";
            }
          } catch (err) {
            showBanner(String(err));
          }
        },
      });
      container.appendChild(
        el("div", { class: "page-row" }, [
          el("div", { dir: "auto", text: p.title || p.url }),
          el("div", { class: "meta", text: `${p.url} · ${fmtTime(p.fetched_at)}` }),
          el("div", { class: "row-actions" }, [
            el("button", { type: "button", text: "Open in Reader", onclick: () => openReader(p.url, true) }),
            el("button", { type: "button", text: "Re-index", onclick: () => openReader(p.url, false) }),
            pinBtn,
            el("button", {
              type: "button",
              class: "danger",
              text: "Delete",
              onclick: async () => {
                try {
                  await rpc("index.forget", { url: p.url });
                  loadDomainPages(host, container);
                } catch (err) {
                  showBanner(String(err));
                }
              },
            }),
          ]),
        ])
      );
    }
  } catch (err) {
    clear(container);
    container.appendChild(el("div", { class: "muted", text: String(err) }));
  }
}

// --- Monitors ---

async function callTool(name, args = {}) {
  return rpc("tools.call", { name, args });
}

async function loadMonitors() {
  const list = document.getElementById("monitors-list");
  const log = document.getElementById("monitors-log");
  clear(list);
  clear(log);
  list.appendChild(el("div", { class: "muted", text: "Loading…" }));
  try {
    const [mRes, lRes] = await Promise.all([
      callTool("monitor_list", {}),
      callTool("monitor_log", { limit: 30 }),
    ]);
    clear(list);
    const monitors = mRes?.structured?.monitors || mRes?.structured || [];
    if (!Array.isArray(monitors) || monitors.length === 0) {
      list.appendChild(el("div", { class: "muted", text: "No monitors configured." }));
    } else {
      for (const m of monitors) {
        const id = m.id;
        list.appendChild(
          el("div", { class: "card" }, [
            el("div", { class: "card-title", dir: "auto", text: m.url || m.query || String(id) }),
            el("div", { class: "meta", text: `Every ${m.every || m.interval || "?"} · Status: ${m.status || "active"}` }),
            el("div", { class: "row-actions" }, [
              el("button", {
                type: "button",
                text: "Check now",
                onclick: async () => {
                  try {
                    await callTool("monitor_check", { id });
                    loadMonitors();
                  } catch (err) {
                    showBanner(String(err));
                  }
                },
              }),
              el("button", {
                type: "button",
                class: "danger",
                text: "Remove",
                onclick: async () => {
                  try {
                    await callTool("monitor_remove", { id });
                    loadMonitors();
                  } catch (err) {
                    showBanner(String(err));
                  }
                },
              }),
            ]),
          ])
        );
      }
    }

    const events = lRes?.structured?.events || lRes?.structured || [];
    if (!Array.isArray(events) || events.length === 0) {
      log.appendChild(el("div", { class: "muted", text: "No recent changes recorded." }));
    } else {
      for (const ev of events) {
        log.appendChild(
          el("div", { class: "card" }, [
            el("div", { class: "card-title", dir: "auto", text: ev.summary || ev.title || ev.kind || "Change" }),
            el("div", { class: "meta", text: `${ev.url || ev.monitor_id || ""} · ${fmtTime(ev.at || ev.created_at)}` }),
          ])
        );
      }
    }
  } catch (err) {
    clear(list);
    showBanner(String(err));
  }
}

async function pollMonitorAlerts(isBaseline) {
  try {
    const res = await callTool("monitor_log", { limit: 20 });
    const events = res?.structured?.events || res?.structured || [];
    if (!Array.isArray(events)) return;
    for (const ev of events) {
      const key = String(ev.id ?? `${ev.monitor_id}-${ev.at || ev.created_at}-${ev.kind}`);
      if (!state.seenMonitorEvents.has(key)) {
        state.seenMonitorEvents.add(key);
        if (!isBaseline && ev.kind !== "error") {
          invoke("notify_monitor", {
            title: "Furrowly Monitor",
            body: String(ev.summary || ev.title || ev.url || "A monitored page changed."),
          }).catch(() => {});
        }
      }
    }
  } catch {
    // Ignore polling failures silently.
  }
}

// --- Datasets ---

async function loadDatasets() {
  const list = document.getElementById("datasets-list");
  clear(list);
  list.appendChild(el("div", { class: "muted", text: "Loading…" }));
  try {
    const res = await rpc("dataset.list", { limit: 50 });
    clear(list);
    const items = res?.datasets || [];
    if (items.length === 0) {
      list.appendChild(el("div", { class: "muted", text: "No dataset jobs yet." }));
      return;
    }
    for (const d of items) {
      list.appendChild(
        el("div", { class: "card" }, [
          el("div", { class: "card-title", dir: "auto", text: d.description || d.id }),
          el("div", { class: "row-actions" }, [
            el("span", { class: d.status === "failed" ? "badge warn" : "badge ok", text: d.status }),
            el("span", { class: "meta", text: `${d.rows} rows · ${d.done} done · ${d.pending} pending · ${d.running} running · ${d.failed} failed` }),
          ]),
          el("div", { class: "meta", text: `Created ${fmtTime(d.created_at)}${d.finished_at ? ` · Finished ${fmtTime(d.finished_at)}` : ""}` }),
          d.error ? el("div", { class: "muted", dir: "auto", text: d.error }) : null,
        ])
      );
    }
  } catch (err) {
    clear(list);
    showBanner(String(err));
  }
}

// --- Dashboard ---

async function loadDashboard() {
  const grid = document.getElementById("dashboard-grid");
  const extra = document.getElementById("dashboard-extra");
  clear(grid);
  clear(extra);
  try {
    const [status, resources] = await Promise.all([
      rpc("index.status", {}),
      rpc("resources.get", {}),
    ]);
    const stats = [
      ["Documents", status.documents],
      ["Passages", status.passages],
      ["Storage", `${fmtBytes(status.db_bytes)} / ${fmtBytes(status.budget_bytes)}`],
      ["Queue", resources.crawl_queue_len ?? 0],
      ["Local HTTP API", resources.http?.listening ? `Port ${resources.http.port}` : "Off"],
    ];
    for (const [label, value] of stats) {
      grid.appendChild(
        el("div", { class: "stat-card" }, [
          el("div", { class: "stat-label", text: label }),
          el("div", { class: "stat-value", text: String(value) }),
        ])
      );
    }
    if (status.vectors) {
      extra.appendChild(
        el("div", { class: "card" }, [
          el("div", { class: "card-title", text: `Semantic index (${status.vectors.model})` }),
          el("div", { class: "meta", text: `State: ${status.vectors.state} · Ready: ${status.vectors.ready} · Backlog: ${status.vectors.backlog} · Failed: ${status.vectors.failed}` }),
        ])
      );
    }
    if (Array.isArray(status.provider_breakers) && status.provider_breakers.length > 0) {
      for (const b of status.provider_breakers) {
        extra.appendChild(
          el("div", { class: "card" }, [
            el("div", { class: "card-title", text: `Provider: ${b.name}` }),
            el("div", { class: "meta", text: `State: ${b.state}${b.auth_failed ? " · Auth failed" : ""}` }),
          ])
        );
      }
    }
  } catch (err) {
    showBanner(String(err));
  }
}

// --- Settings ---

const PROVIDER_DEFS = [
  { type: "brave", label: "Brave", field: "api_key", placeholder: "API key (leave blank to keep)" },
  { type: "tavily", label: "Tavily", field: "api_key", placeholder: "API key (leave blank to keep)" },
  { type: "searxng", label: "SearXNG", field: "base_url", placeholder: "https://searx.example.com" },
  { type: "marginalia", label: "Marginalia", field: "api_key", placeholder: "API key (leave blank to keep)" },
];

async function loadSettings() {
  setSettingsNotice("");
  const container = document.getElementById("providers-form");
  clear(container);
  try {
    const s = await rpc("settings.get", {});
    document.getElementById("setting-record-history").checked = Boolean(s.record_history);
    const byType = new Map((s.providers || []).map((p) => [p.type, p]));
    for (const def of PROVIDER_DEFS) {
      const existing = byType.get(def.type);
      const input = el("input", {
        type: def.field === "api_key" ? "password" : "url",
        id: `prov-${def.type}`,
        placeholder: def.placeholder,
        value: def.field === "base_url" ? existing?.base_url || "" : "",
      });
      const toggle = el("input", {
        type: "checkbox",
        id: `prov-en-${def.type}`,
        checked: Boolean(existing),
        "aria-label": `Enable ${def.label}`,
      });
      const badge = el("span", {
        class: "badge",
        text: def.field === "api_key" ? (existing?.key_set ? "Key set" : "Not set") : existing?.base_url ? "Set" : "Not set",
      });
      const testBtn = el("button", {
        type: "button",
        text: "Test",
        onclick: async () => {
          setSettingsNotice(`Testing ${def.label}…`);
          const val = input.value.trim();
          const candidate =
            def.field === "base_url"
              ? { type: def.type, base_url: val }
              : val
              ? { type: def.type, api_key: val }
              : { type: def.type };
          try {
            const res = await rpc("providers.test", { provider: candidate });
            setSettingsNotice(`${def.label}: ${res.message}`, Boolean(res.ok));
          } catch (err) {
            setSettingsNotice(`${def.label}: ${err}`, false);
          }
        },
      });
      container.appendChild(
        el("div", { class: "provider-row" }, [
          el("label", { class: "checkbox-row", for: `prov-en-${def.type}` }, [toggle, el("span", { text: def.label })]),
          input,
          badge,
          testBtn,
        ])
      );
    }
  } catch (err) {
    setSettingsNotice(String(err), false);
  }
}

async function saveProviders() {
  const providers = [];
  for (const def of PROVIDER_DEFS) {
    const enabled = document.getElementById(`prov-en-${def.type}`)?.checked;
    if (!enabled) continue;
    const val = document.getElementById(`prov-${def.type}`)?.value.trim() || "";
    if (def.field === "base_url") {
      if (val) providers.push({ type: def.type, base_url: val });
    } else {
      providers.push(val ? { type: def.type, api_key: val } : { type: def.type });
    }
  }
  try {
    await rpc("settings.update", { providers });
    setSettingsNotice("Providers saved.", true);
    await loadSettings();
  } catch (err) {
    setSettingsNotice(String(err), false);
  }
}

// --- Wiring ---

function init() {
  for (const btn of document.querySelectorAll(".nav-btn")) {
    btn.addEventListener("click", () => switchView(btn.dataset.view));
  }
  document.getElementById("search-form").addEventListener("submit", runSearch);
  for (const btn of document.querySelectorAll(".mode-btn")) {
    btn.addEventListener("click", () => {
      state.mode = btn.dataset.mode;
      for (const b of document.querySelectorAll(".mode-btn")) {
        b.setAttribute("aria-selected", b === btn ? "true" : "false");
      }
      if (state.lastQuery) runSearch();
    });
  }

  document.getElementById("index-refresh").addEventListener("click", loadIndex);
  document.getElementById("index-add-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const url = document.getElementById("index-add-url").value.trim();
    if (!url) return;
    try {
      await rpc("index.add", { url });
      document.getElementById("index-add-url").value = "";
      loadIndex();
    } catch (err) {
      showBanner(String(err));
    }
  });

  document.getElementById("monitors-refresh").addEventListener("click", loadMonitors);
  document.getElementById("monitor-add-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const target = document.getElementById("monitor-target").value.trim();
    const kind = document.getElementById("monitor-kind").value;
    const every = document.getElementById("monitor-every").value;
    if (!target) return;
    try {
      const args = kind === "query" ? { query: target, every } : { url: target, every };
      await callTool("monitor_add", args);
      document.getElementById("monitor-target").value = "";
      loadMonitors();
    } catch (err) {
      showBanner(String(err));
    }
  });

  document.getElementById("datasets-refresh").addEventListener("click", loadDatasets);
  document.getElementById("dashboard-refresh").addEventListener("click", loadDashboard);
  document.getElementById("providers-save").addEventListener("click", saveProviders);

  document.getElementById("token-reveal").addEventListener("click", async () => {
    const field = document.getElementById("http-token-field");
    const btn = document.getElementById("token-reveal");
    if (!state.tokenVisible) {
      try {
        const res = await rpc("http.token", {});
        state.tokenValue = res.token || "";
        field.value = state.tokenValue;
        field.type = "text";
        btn.textContent = "Hide";
        state.tokenVisible = true;
      } catch (err) {
        setSettingsNotice(String(err), false);
      }
    } else {
      field.type = "password";
      field.value = "";
      btn.textContent = "Reveal";
      state.tokenVisible = false;
    }
  });

  document.getElementById("token-copy").addEventListener("click", async () => {
    try {
      if (!state.tokenValue) {
        const res = await rpc("http.token", {});
        state.tokenValue = res.token || "";
      }
      await navigator.clipboard.writeText(state.tokenValue);
      setSettingsNotice("Token copied to clipboard.", true);
    } catch (err) {
      setSettingsNotice(String(err), false);
    }
  });

  document.getElementById("token-rotate").addEventListener("click", async () => {
    if (!confirm("Rotate the HTTP API token? Existing clients will need the new token.")) return;
    try {
      const res = await rpc("http.rotate_token", {});
      state.tokenValue = res.token || "";
      if (state.tokenVisible) document.getElementById("http-token-field").value = state.tokenValue;
      setSettingsNotice("Token rotated.", true);
    } catch (err) {
      setSettingsNotice(String(err), false);
    }
  });

  document.getElementById("mcp-load").addEventListener("click", async () => {
    const target = document.getElementById("mcp-client").value;
    const out = document.getElementById("mcp-output");
    try {
      out.textContent = await invoke("mcp_config", { target });
    } catch (err) {
      out.textContent = String(err);
    }
  });

  document.getElementById("mcp-copy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(document.getElementById("mcp-output").textContent || "");
      setSettingsNotice("MCP snippet copied.", true);
    } catch (err) {
      setSettingsNotice(String(err), false);
    }
  });

  document.getElementById("setting-record-history").addEventListener("change", async (e) => {
    try {
      await rpc("settings.update", { record_history: e.target.checked });
      setSettingsNotice("History preference updated.", true);
    } catch (err) {
      setSettingsNotice(String(err), false);
    }
  });

  document.getElementById("history-clear").addEventListener("click", async () => {
    if (!confirm("Clear your local search history?")) return;
    try {
      await rpc("history.clear", {});
      setSettingsNotice("Search history cleared.", true);
    } catch (err) {
      setSettingsNotice(String(err), false);
    }
  });

  document.addEventListener("keydown", (e) => {
    const tag = document.activeElement?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if (e.key === "/") {
      e.preventDefault();
      switchView("search");
      document.getElementById("search-input").focus();
    } else if (e.key >= "1" && e.key <= "7") {
      switchView(VIEW_KEYS[Number(e.key) - 1]);
    }
  });

  checkCore();
}

init();
