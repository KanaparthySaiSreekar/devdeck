// DevDeck widget. The Rust side samples once a second and emits "tick" with a full
// snapshot; this file only draws it and forwards clicks.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const appWindow = window.__TAURI__.window.getCurrentWindow();

const $ = (sel, el = document) => el.querySelector(sel);
const units = new Map(); // id -> { el, r: refs }
const expanded = new Set(JSON.parse(localStorage.getItem("expanded") || "[]"));
const pending = new Map(); // id -> { kind: "start" | "stop", at }
let last = null;
let bannerTimer = 0;

// ------------------------------------------------------------------ formatting

const pad = (n) => String(n).padStart(2, "0");
const MB = 1048576;
const GB = 1073741824;

function bytes(b) {
  if (b == null) return "–";
  if (b < MB) return `${Math.round(b / 1024)} KB`;
  if (b < GB) return `${(b / MB).toFixed(b < 10 * MB ? 1 : 0)} MB`;
  return `${(b / GB).toFixed(b < 10 * GB ? 2 : 1)} GB`;
}
function rate(b) {
  if (!b || b < 1) return "0 B/s";
  if (b < 1024) return `${Math.round(b)} B/s`;
  if (b < MB) return `${(b / 1024).toFixed(1)} KB/s`;
  return `${(b / MB).toFixed(1)} MB/s`;
}
function clock(s) {
  s = Math.floor(s);
  if (s >= 86400) return `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
}
function span(s) {
  s = Math.max(0, Math.round(s));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`;
}
function ago(t, now) {
  if (!t) return "never";
  const d = now - t;
  if (d < 45) return "just now";
  if (d < 3600) return `${Math.round(d / 60)} min ago`;
  if (d < 86400) return `${Math.round(d / 3600)} h ago`;
  return `${Math.round(d / 86400)} d ago`;
}
const secs = (s) => (s == null ? "–" : `${s.toFixed(1)} s`);
const pct = (v) => `${v < 10 ? v.toFixed(1) : Math.round(v)}%`;
const num = (n) => (n == null ? "–" : n.toLocaleString("en-US"));
const set = (el, text) => {
  if (el.textContent !== text) el.textContent = text;
};

// ------------------------------------------------------------------ banner

function say(msg) {
  const b = $("#banner");
  b.textContent = msg;
  b.hidden = false;
  clearTimeout(bannerTimer);
  bannerTimer = setTimeout(() => (b.hidden = true), 9000);
}
$("#banner").addEventListener("click", (e) => (e.currentTarget.hidden = true));

async function act(cmd, args) {
  try {
    await invoke(cmd, args);
    return true;
  } catch (e) {
    say(String(e));
    return false;
  }
}

// ------------------------------------------------------------------ charts

/** Area + line paths for `vals` in a w×h box, newest on the right, 0..max. */
function paths(vals, w, h, max, slots) {
  if (!vals.length) return ["", ""];
  const step = w / Math.max(1, slots - 1);
  const x0 = w - (vals.length - 1) * step;
  const y = (v) => h - Math.min(1, v / max) * h;
  let line = "";
  vals.forEach((v, i) => (line += `${i ? "L" : "M"}${(x0 + i * step).toFixed(1)},${y(v).toFixed(1)}`));
  const area = `${line}L${w},${h}L${x0.toFixed(1)},${h}Z`;
  return [area, line];
}

function niceMax(v, floor) {
  const m = Math.max(v, floor);
  const p = Math.pow(10, Math.floor(Math.log10(m)));
  for (const k of [1, 2, 2.5, 5, 10]) if (k * p >= m) return k * p;
  return 10 * p;
}

function drawSpark(svg, hist) {
  const vals = hist.slice(-60);
  const max = niceMax(Math.max(0, ...vals), 5);
  const [area, line] = paths(vals, 60, 16, max, 60);
  svg.querySelector(".area").setAttribute("d", area);
  svg.querySelector(".line").setAttribute("d", line);
}

const chartFmt = { cpu: (v) => pct(v), mem: (v) => bytes(v * MB), gpu: (v) => pct(v) };

/** "Compute_0" -> "compute", "VideoDecode" -> "video decode" */
const gpuLoad = (p) => (p.gpuUtil < 0.5 ? "idle" : `${pct(p.gpuUtil)} ${engineName(p.gpuEngine)}`);

function engineName(kind) {
  const base = String(kind || "").replace(/_\d+$/, "").toLowerCase();
  const names = { "3d": "3D", compute: "compute", cuda: "CUDA", copy: "copy", videodecode: "video decode", videoencode: "video encode", videoprocessing: "video processing", security: "security" };
  return names[base] || base || "GPU";
}

function drawChart(fig, hist, current) {
  const svg = fig.querySelector("svg");
  const w = svg.clientWidth || 160;
  const h = 40;
  const k = fig.dataset.k;
  const peak = Math.max(0, ...hist);
  const max = k === "mem" ? niceMax(peak * 1.15, 64) : Math.min(100, niceMax(peak, 5));
  svg.setAttribute("viewBox", `0 0 ${w} ${h}`);
  const [area, line] = paths(hist, w, h, max, 120);
  const hover = fig._hover;
  let hair = "";
  let label = `${chartFmt[k](current)}`;
  if (hover != null && hist.length) {
    const step = w / 119;
    const x0 = w - (hist.length - 1) * step;
    const i = Math.max(0, Math.min(hist.length - 1, Math.round((hover - x0) / step)));
    const x = x0 + i * step;
    const back = hist.length - 1 - i;
    hair = `<line class="hair" x1="${x}" x2="${x}" y1="0" y2="${h}"/>`;
    label = `${chartFmt[k](hist[i])} ${back ? `${back} s ago` : "now"}`;
  } else if (!fig.closest(".unit[data-gpu]")) {
    label += `, peak ${chartFmt[k](peak)}`; // three charts side by side have no room for it
  }
  svg.innerHTML =
    `<line class="grid" x1="0" x2="${w}" y1="0.5" y2="0.5"/>` +
    `<path class="area" d="${area}"/><path class="line" d="${line}"/>${hair}`;
  set(fig.querySelector(".cv"), label);
  fig.title = `Peak ${chartFmt[k](peak)}, scale 0 to ${chartFmt[k](max)}`;
}

// ------------------------------------------------------------------ units

function createUnit(p) {
  const el = $("#unit-tpl").content.firstElementChild.cloneNode(true);
  const r = {
    led: $(".led", el),
    name: $(".name", el),
    label: $(".label", el),
    ports: $(".ports", el),
    go: $(".go", el),
    power: $(".power", el),
    state: $(".state", el),
    up: $(".up", el),
    spark: $(".spark", el),
    cpu: $(".cpu", el),
    mem: $(".mem", el),
    vram: $(".vram b", el),
    vramCell: $(".vram", el),
    detail: $(".detail", el),
    charts: [...el.querySelectorAll(".chart")],
    stats: $(".stats", el),
    meta: $(".meta", el),
    tree: $(".tree", el),
    log: $(".log", el),
    actions: $(".actions", el),
  };
  const u = { el, r, id: p.id, data: p };

  r.name.addEventListener("click", () => {
    if (expanded.has(u.id)) expanded.delete(u.id);
    else expanded.add(u.id);
    localStorage.setItem("expanded", JSON.stringify([...expanded]));
    paintUnit(u, u.data, last);
    if (expanded.has(u.id)) refreshLog(u, true);
  });

  r.power.addEventListener("click", async () => {
    const s = u.data.status;
    if (s === "live" || s === "booting") {
      pending.set(u.id, { kind: "stop", at: Date.now() });
      paintUnit(u, u.data, last);
      if (!(await act("stop", { id: u.id }))) pending.delete(u.id);
    } else if (s === "off" || s === "crashed") {
      pending.set(u.id, { kind: "start", at: Date.now() });
      paintUnit(u, u.data, last);
      if (!(await act("start", { id: u.id }))) pending.delete(u.id);
      if (last) paintUnit(u, u.data, last);
    }
  });

  r.go.addEventListener("click", () => act("open_url", { id: u.id }));

  r.charts.forEach((fig) => {
    const svg = fig.querySelector("svg");
    svg.addEventListener("mousemove", (e) => {
      fig._hover = e.offsetX;
      drawChart(fig, histFor(u, fig), currentFor(u, fig));
    });
    svg.addEventListener("mouseleave", () => {
      fig._hover = null;
      drawChart(fig, histFor(u, fig), currentFor(u, fig));
    });
  });

  r.actions.addEventListener("click", async (e) => {
    const b = e.target.closest("button");
    if (!b) return;
    const id = u.id;
    switch (b.dataset.act) {
      case "open": return act("open_url", { id });
      case "restart":
        pending.set(id, { kind: "start", at: Date.now() });
        if (!(await act("restart", { id }))) pending.delete(id);
        return;
      case "folder": return act("open_dir", { id });
      case "terminal": return act("open_terminal", { id });
      case "log": return act("open_log", { id });
      case "kill": return act("kill_external", { id });
    }
  });

  units.set(p.id, u);
  return u;
}

const histFor = (u, fig) => ({ cpu: u.data.cpuHist, mem: u.data.memHist, gpu: u.data.gpuHist })[fig.dataset.k] || [];
const currentFor = (u, fig) => ({ cpu: u.data.cpu, mem: (u.data.mem || 0) / MB, gpu: u.data.gpuUtil })[fig.dataset.k] || 0;

/** The status to draw: the real one, unless a click is still on its way. */
function shownStatus(p) {
  const pend = pending.get(p.id);
  if (!pend) return p.status;
  const age = Date.now() - pend.at;
  if (pend.kind === "start") {
    if (age > 8000 || ["booting", "live", "crashed", "external"].includes(p.status) && age > 300) {
      pending.delete(p.id);
      return p.status;
    }
    return "booting";
  }
  if (age > 8000 || ["off", "crashed"].includes(p.status)) {
    pending.delete(p.id);
    return p.status;
  }
  return "stopping";
}

function stateWord(status) {
  return { live: "live", booting: "booting", stopping: "stopping", off: "off", crashed: "crashed", external: "outside" }[status];
}

function paintUnit(u, p, snap) {
  u.data = p;
  const { r, el } = u;
  const now = snap ? snap.now : Date.now() / 1000;
  const status = shownStatus(p);
  const running = status === "live" || status === "booting" || status === "stopping";
  if (el.dataset.status !== status) el.dataset.status = status;
  if (p.gpuSeen) el.dataset.gpu = "1";
  else delete el.dataset.gpu;

  set(r.label, p.name + (p.missing ? " (removed)" : ""));
  r.name.title = `${p.cmd}\n${p.dir}`;

  // ports: configured ones lit when something of ours listens on them, plus surprises
  const listening = new Set((p.listening || []).map((l) => l.port));
  const chips = (p.cfgPorts || []).map((port) => [port, listening.has(port), false]);
  for (const port of listening) if (!p.cfgPorts.includes(port)) chips.push([port, true, true]);
  const key = JSON.stringify(chips);
  if (r.ports.dataset.key !== key) {
    r.ports.dataset.key = key;
    r.ports.replaceChildren(
      ...chips.map(([port, on, extra]) => {
        const s = document.createElement("span");
        s.textContent = `:${port}`;
        if (on) s.className = extra ? "on extra" : "on";
        s.title = extra ? `Also listening on ${port} (not in projects.json)` : on ? `Listening on ${port}` : `Expected on ${port}`;
        return s;
      })
    );
  }

  r.go.hidden = status !== "live" || !p.url;
  r.power.disabled = status === "external" || status === "stopping";
  const verb = running ? "Stop" : "Start";
  r.power.setAttribute("aria-label", `${verb} ${p.name}`);
  r.power.title = status === "external" ? "Running outside DevDeck: expand to end it" : `${verb} ${p.name}`;

  // readout
  set(r.state, stateWord(status));
  if (running) {
    set(r.up, p.pid ? clock(p.uptime) : "");
    r.up.title = p.boot != null ? `Booted in ${secs(p.boot)}` : "Waiting for the port to open";
    drawSpark(r.spark, p.cpuHist || []);
    set(r.cpu, p.pid ? pct(p.cpu) : "");
    set(r.mem, p.pid ? bytes(p.mem) : "");
    r.mem.title = "Private working set: what Task Manager shows as Memory";
    if (p.gpuSeen) {
      set(r.vram, bytes(p.vram));
      r.vramCell.title = `Dedicated GPU memory: ${bytes(p.vram)} now, ${bytes(p.vramPeak)} peak this run. GPU ${gpuLoad(p)}.`;
    }
  } else if (status === "crashed") {
    set(r.up, `exit ${p.exitCode ?? "?"}, ${ago(p.endedAt, now)}`);
    r.up.title = "It stopped on its own. Expand for the last log lines.";
  } else if (status === "external") {
    const x = p.external;
    set(r.up, `${x.name} pid ${x.pid} on :${x.port}`);
    r.up.title = "Started outside DevDeck (another terminal?)";
  } else {
    const lastRan = p.stats.lastEnd || p.stats.lastStart;
    set(r.up, lastRan ? `last ran ${ago(lastRan, now)}` : "never started here");
    r.up.title = "";
  }

  // detail
  const open = expanded.has(p.id);
  r.name.setAttribute("aria-expanded", String(open));
  r.detail.hidden = !open;
  if (open) paintDetail(u, p, status, now);
}

function stat(label, value, title) {
  return `<div${title ? ` title="${esc(title)}"` : ""}><dt>${label}</dt><dd>${esc(value)}</dd></div>`;
}
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);

function paintDetail(u, p, status, now) {
  const { r } = u;
  const running = status === "live" || status === "booting" || status === "stopping";
  const st = p.stats;

  if (running) {
    for (const fig of r.charts) {
      fig.hidden = fig.dataset.k === "gpu" && !p.gpuSeen;
      if (!fig.hidden) drawChart(fig, histFor(u, fig), currentFor(u, fig));
    }
  }

  let html = "";
  if (running) {
    html += stat(
      "Processes",
      `${p.procs} now, ${p.procsTotal} total`,
      p.escaped
        ? `Alive now / ever started. ${p.escaped} of them run outside the job (Microsoft Store apps such as Store pwsh); DevDeck follows them by parent process and stops them too.`
        : "Processes in this server's job: alive now / ever started"
    );
    html += stat("Threads", num(p.threads));
    html += stat("Handles", num(p.handles));
    html += stat("Working set", bytes(p.ws), "Resident memory including pages shared with other processes");
    html += stat("Private bytes", bytes(p.private), "Committed memory only this tree uses");
    html += stat("Peak commit", bytes(p.peakCommit), "Highest memory the whole tree had committed at once");
    html += stat("Page faults", `${num(Math.round(p.faults))}/s`);
    html += stat("Disk read", rate(p.ioR), `${bytes(p.ioRTotal)} since start`);
    html += stat("Disk write", rate(p.ioW), `${bytes(p.ioWTotal)} since start`);
    if (p.gpuSeen) {
      html += stat("VRAM", bytes(p.vram), "Dedicated GPU memory of the whole tree, like Task Manager's Dedicated GPU memory column");
      html += stat("VRAM peak", bytes(p.vramPeak), `Most dedicated GPU memory this run has held. Shared GPU memory now: ${bytes(p.gpuShared)}`);
      html += stat("GPU", gpuLoad(p), "The busiest GPU engine across the tree, and its type");
    }
    html += stat("Boot", p.boot != null ? secs(p.boot) : "waiting", `From start to the port answering. Best ${secs(st.bestBoot)}, average ${secs(st.avgBoot)}`);
    html += stat("Starts", num(st.starts));
    html += stat("Run time, all", span(st.lifetime), "Total time this server has run from DevDeck");
  } else {
    html += stat("Starts", num(st.starts));
    html += stat("Run time, all", span(st.lifetime));
    html += stat("Last ran", ago(st.lastEnd || st.lastStart, now));
    html += stat("Best boot", secs(st.bestBoot));
    html += stat("Average boot", secs(st.avgBoot));
    html += stat("Ports", (p.cfgPorts || []).map((x) => `:${x}`).join(" ") || "none");
  }
  if (r.stats.innerHTML !== html) r.stats.innerHTML = html;

  // listening sockets + git
  let meta = "";
  if (running && p.listening.length) {
    meta += `<p><span class="k">Listening</span><span class="v">${esc(p.listening.map((l) => `${l.addr}:${l.port}`).join("  "))}</span></p>`;
  }
  if (status === "external" && p.external) {
    meta += `<p><span class="k">Held by</span><span class="v">${esc(`${p.external.name}, pid ${p.external.pid}, port ${p.external.port}`)}</span></p>`;
  }
  if (p.git) {
    const g = p.git;
    const bits = [g.branch];
    bits.push(g.dirty ? `${g.dirty} uncommitted` : "clean");
    if (g.upstream && (g.ahead || g.behind)) bits.push(`${g.ahead} ahead, ${g.behind} behind`);
    meta += `<p><span class="k">Git</span><span class="v">${esc(bits.join(", "))}</span></p>`;
    if (g.lastCommit) {
      meta += `<p title="${esc(g.subject)}"><span class="k">Last commit</span><span class="v">${esc(ago(g.lastCommit, now))}</span>: ${esc(g.subject)}</p>`;
    }
  }
  if (r.meta.innerHTML !== meta) r.meta.innerHTML = meta;

  // process tree (biggest first)
  let tree = "";
  if (running && p.tree.length) {
    const top = p.tree.slice(0, 6);
    for (const t of top) tree += `<span>${esc(t.name)}</span><span>${t.pid}</span><span>${bytes(t.mem)}</span>`;
    if (p.tree.length > top.length) tree += `<span class="more">and ${p.tree.length - top.length} more</span>`;
  }
  if (r.tree.innerHTML !== tree) r.tree.innerHTML = tree;

  const a = (name) => r.actions.querySelector(`[data-act="${name}"]`);
  a("open").disabled = !p.url || status !== "live";
  a("restart").disabled = status === "external" || status === "stopping";
  a("restart").textContent = running ? "Restart" : "Start";
  a("kill").hidden = status !== "external";
}

async function refreshLog(u, force) {
  const lines = await invoke("tail_log", { id: u.id, lines: 60 }).catch(() => []);
  const text = lines.join("\n");
  const log = u.r.log;
  if (!force && log.textContent === text) return;
  const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 24;
  log.textContent = text;
  if (atBottom || force) log.scrollTop = log.scrollHeight;
}

// ------------------------------------------------------------------ the machine

const gb = (b) => (b / GB).toFixed(1);
const deg = (c) => `${Math.round(c)} °C`;
/** Short rate for the strip, never more than three digits: "0 B/s", "8.4 KB/s", "340 KB/s", "1.0 MB/s". */
function rateShort(b) {
  const units = ["B/s", "KB/s", "MB/s", "GB/s"];
  let v = Math.max(0, b || 0);
  let i = 0;
  while (i < units.length - 1 && v >= 999.5) {
    v /= 1024;
    i++;
  }
  return `${i && v < 9.95 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/** Amber from `on` degrees, back to normal only below `off`, so a reading sitting on the line doesn't blink. */
const hot = {};
function hotClass(id, temp, on, off) {
  hot[id] = temp >= on || (!!hot[id] && temp >= off);
  return hot[id] ? "hot" : "";
}

/** A meter's value: one span per field, rebuilt only when something changed. */
function fields(meter, parts) {
  const v = $(".v", meter);
  const list = parts.filter(Boolean).map((p) => (typeof p === "string" ? [p, ""] : p));
  const key = JSON.stringify(list);
  if (v.dataset.key === key) return;
  v.dataset.key = key;
  v.replaceChildren(
    ...list.map(([text, cls]) => {
      const s = document.createElement("span");
      s.textContent = text;
      if (cls) s.className = cls;
      return s;
    })
  );
}

function tip(el, text) {
  if (el.title !== text) el.title = text;
}

function renderGpus(gpus) {
  const box = $("#m-gpus");
  while (box.children.length > gpus.length) box.lastElementChild.remove();
  while (box.children.length < gpus.length) {
    const m = document.createElement("div");
    m.className = "m";
    m.innerHTML = `<i class="k"></i><b class="v"></b>`;
    box.append(m);
  }
  const seen = {};
  gpus.forEach((g, i) => {
    const m = box.children[i];
    const base = g.kind === "integrated" ? "iGPU" : "GPU";
    seen[base] = (seen[base] || 0) + 1;
    set($(".k", m), seen[base] > 1 ? `${base}${seen[base]}` : base);
    // a GPU with live readings has a lot to say: give it the whole row
    m.classList.toggle("wide", g.kind !== "integrated");
    const load = `${pct(g.util)}${g.util >= 0.5 ? ` (busiest engine: ${engineName(g.engine)})` : ""}`;
    if (g.kind === "integrated") {
      fields(m, [pct(g.util), `${gb(g.dedicated + g.shared)} GB`]);
      tip(m, `${g.name}: ${load}. GPU memory in use ${bytes(g.dedicated + g.shared)}: ${bytes(g.dedicated)} dedicated (of ${bytes(g.dedicatedTotal)} set aside) + ${bytes(g.shared)} shared system memory.`);
      return;
    }
    const asleep = g.powerState === 3;
    const live = g.temp != null || g.powerW != null || g.clockMhz != null;
    const nvidia = /nvidia/i.test(g.name);
    fields(m, [
      pct(g.util),
      g.dedicatedTotal ? `${gb(g.dedicated)} / ${gb(g.dedicatedTotal)} GB` : `${gb(g.dedicated)} GB`,
      g.temp != null && [deg(g.temp), hotClass(`gpu${i}`, g.temp, 87, 84)],
      g.powerW != null && `${Math.round(g.powerW)} W`,
      g.clockMhz != null && `${num(g.clockMhz)} MHz`,
      asleep ? ["asleep", "dim"] : !live && g.util < 0.5 && ["idle", "dim"],
    ]);
    const why = asleep
      ? "Powered off: nothing is using it."
      : !nvidia
        ? ""
        : live
          ? "Temperature, power and clock come from NVIDIA's driver while the GPU is busy anyway (or a \"gpu\": true server runs)."
          : "Temperature, power and clock are read only while it's busy, so DevDeck never keeps it from powering down.";
    tip(m, `${g.name}: ${load}. Dedicated memory ${bytes(g.dedicated)} of ${bytes(g.dedicatedTotal)}, shared ${bytes(g.shared)}. ${why}`);
  });
}

function renderSys(s) {
  const cpu = $("#m-cpu");
  fields(cpu, [pct(s.cpu), s.cpuMhz && `${(s.cpuMhz / 1000).toFixed(2)} GHz`, s.cpuTemp != null && [deg(s.cpuTemp), hotClass("cpu", s.cpuTemp, 95, 92)]]);
  tip(
    cpu,
    `${pct(s.cpu)} of ${s.cores} logical cores.` +
      (s.cpuMhz ? ` ${(s.cpuMhz / 1000).toFixed(2)} GHz average clock (Task Manager's Speed).` : "") +
      (s.cpuTemp != null
        ? ` ${deg(s.cpuTemp)}: the firmware's hottest thermal zone (${s.tempZone}). The firmware smooths it, so the CPU sensor's own second-to-second spikes don't show.`
        : "")
  );

  const ram = $("#m-ram");
  fields(ram, [pct((s.memUsed / s.memTotal) * 100), `${gb(s.memUsed)} / ${gb(s.memTotal)} GB`]);
  tip(ram, `${bytes(s.memUsed)} in use, ${bytes(s.memTotal - s.memUsed)} available`);

  renderGpus(s.gpus || []);

  const up = $("#m-up");
  fields(up, [span(s.uptime).replace(/ \d+ min$/, "")]);
  tip(up, "Time since Windows started");

  const disk = $("#m-disk");
  fields(disk, [`R ${rateShort(s.diskR)}`, `W ${rateShort(s.diskW)}`]);
  tip(disk, `All disks: reading ${rate(s.diskR)}, writing ${rate(s.diskW)}, busy ${pct(s.diskActive)} of the time (Task Manager's Active time)`);

  const net = $("#m-net");
  fields(net, [`↓ ${rateShort(s.netRx)}`, `↑ ${rateShort(s.netTx)}`]);
  tip(net, `Wi-Fi and Ethernet: ${rate(s.netRx)} received, ${rate(s.netTx)} sent. VPN tunnels such as Tailscale aren't added on top, since their traffic already crosses those adapters.`);
}

// ------------------------------------------------------------------ frame

function render(snap) {
  last = snap;
  renderSys(snap.sys);

  if (snap.configError) say(snap.configError);

  const list = $("#units");
  const ids = snap.projects.map((p) => p.id);
  for (const p of snap.projects) paintUnit(units.get(p.id) || createUnit(p), p, snap);
  for (const [id, u] of units) {
    if (!ids.includes(id)) {
      u.el.remove();
      units.delete(id);
    }
  }
  ids.forEach((id, i) => {
    const el = units.get(id).el;
    if (list.children[i] !== el) list.insertBefore(el, list.children[i] || null);
  });
  $("#empty").hidden = ids.length > 0;

  const running = snap.projects.filter((p) => ["live", "booting", "stopping"].includes(p.status)).length;
  set($("#live-count"), `${running} of ${snap.projects.length} running`);
  $("#stop-all").disabled = running === 0;
  set($("#deck-mem"), `DevDeck itself ${bytes(snap.deckMem)}`);
  $("#pin").setAttribute("aria-pressed", String(snap.pinned));

  for (const id of expanded) {
    const u = units.get(id);
    if (u) refreshLog(u, false);
  }
}

// window follows content height
let lastFit = 0;
new ResizeObserver(() => {
  const h = Math.ceil($("#deck").getBoundingClientRect().height);
  if (h !== lastFit) {
    lastFit = h;
    invoke("fit", { height: h });
  }
}).observe($("#deck"));

// drag by the header (but not its buttons)
$("#ears").addEventListener("mousedown", (e) => {
  if (e.button === 0 && !e.target.closest("button")) appWindow.startDragging();
});

$("#pin").addEventListener("click", () => {
  const pinned = $("#pin").getAttribute("aria-pressed") !== "true";
  $("#pin").setAttribute("aria-pressed", String(pinned));
  act("set_pinned", { pinned });
});
$("#hide").addEventListener("click", () => act("hide"));
$("#stop-all").addEventListener("click", () => act("stop_all"));
$("#edit").addEventListener("click", () => act("open_config"));

listen("tick", (e) => render(e.payload));
listen("pinned", (e) => $("#pin").setAttribute("aria-pressed", String(e.payload)));

(async () => {
  try {
    render(await invoke("snapshot"));
  } finally {
    requestAnimationFrame(() => invoke("ready"));
  }
})();
