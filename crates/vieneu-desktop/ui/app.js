/* VieNeu TTS Rust — Standalone Desktop Frontend */
(() => {
  "use strict";

  const SESSION_TOKEN = window.__VIENEU_SESSION__ || "";
  const icon = (name, cls = "") => (window.VN_ICONS ? window.VN_ICONS.icon(name, cls) : "");
  const hydrateIcons = () => window.VN_ICONS && window.VN_ICONS.hydrateIcons(document);

  const PROMPT_TEMPLATES = [
    { label: "Chào hỏi", text: "Xin chào! Chúc bạn một ngày làm việc thật nhẹ nhàng và hiệu quả." },
    { label: "Tin tức", text: "Bản tin sáng nay ghi nhận thời tiết mát mẻ trên cả ba miền, rất thuận lợi cho các hoạt động ngoài trời." },
    { label: "Kể chuyện", text: "Buổi chiều mưa phùn giăng nhẹ trên con phố cũ. Tiếng chuông chùa xa xa vọng lại khiến lòng người bỗng chậm nhịp." },
    { label: "Đời thường", text: "Tối nay rảnh không, mình ghé quán quen làm ly cà phê rồi tâm sự vài chuyện vui nhé!" },
  ];

  // Officially supported inline tags parsed by `crates/vieneu-tts/src/prosody.rs`
  const INLINE_TAGS = [
    // Trained neural paralinguistic tokens (<|emotion_1..3|>)
    { tag: "[cười]", kind: "neural", tip: "Tiếng cười tự nhiên (hiệu ứng chính thức)" },
    { tag: "[thở dài]", kind: "neural", tip: "Tiếng thở dài tự nhiên (hiệu ứng chính thức)" },
    { tag: "[hắng giọng]", kind: "neural", tip: "Tiếng hắng giọng (hiệu ứng chính thức)" },
    { sep: true },
    // Explicit silence pauses
    { tag: "[nghỉ]", kind: "pause", tip: "Ngắt nghỉ ngắn 0.45 giây" },
    { tag: "[nghỉ 1s]", kind: "pause", tip: "Ngắt nghỉ 1 giây" },
    { tag: "[nghỉ 2s]", kind: "pause", tip: "Ngắt nghỉ 2 giây" },
    { sep: true },
    // Spoken Vietnamese conversational cues
    { tag: "[ừm]", kind: "cue", tip: "Từ đệm ngập ngừng tự nhiên" },
    { tag: "[ờm]", kind: "cue", tip: "Từ đệm suy nghĩ" },
    { tag: "[ồ]", kind: "cue", tip: "Thán từ ngạc nhiên" },
    { tag: "[á]", kind: "cue", tip: "Thán từ giật mình" },
    { tag: "[suỵt]", kind: "cue", tip: "Thì thầm ra hiệu im lặng" },
  ];

  const EMOTIONS = [
    { id: "neutral", label: "Bình thường" },
    { id: "happy", label: "Vui vẻ" },
    { id: "sad", label: "Buồn" },
    { id: "angry", label: "Tức giận" },
    { id: "urgent", label: "Gấp gáp" },
    { id: "whisper", label: "Thì thầm" },
    { id: "story", label: "Kể chuyện" },
    { id: "serious", label: "Nghiêm túc" },
  ];

  const state = {
    activeTab: "studio",
    theme: localStorage.getItem("vn_theme") || "dark",
    status: null,
    presets: [],
    customVoices: [],
    selectedVoice: "",
    emotion: "neutral",
    filters: { region: "all", gender: null, style: null, featured: false, search: "" },
    previewCache: new Map(),
    previewingVoiceId: null,
    history: [],
    currentTrack: null,
    waveformPeaks: new Float32Array(72),
    lastFallbackNotice: "",
    // Voice clone + mic + drag-handle trimmer
    cloneRefBlob: null,
    cloneRefName: "",
    cloneAudioBuffer: null,
    cloneTrimPeaks: null,
    cloneDuration: 0,
    trimStart: 0,
    trimEnd: 0,
    recommendedStart: 0,
    recommendedEnd: 0,
    trimDragMode: null, // "left" | "right" | "move" | "new"
    trimDragOriginX: 0,
    trimDragOrigStart: 0,
    trimDragOrigEnd: 0,
    trimPlaySource: null,
    trimPlayStartedAt: 0,
    trimPlayOffset: 0,
    trimPlayRaf: null,
    trimPlaying: false,
    recording: false,
    recMode: "webaudio", // "webaudio" | "mediarecorder"
    recCtx: null,
    recStream: null,
    recNode: null,
    recAnalyser: null,
    recMediaRecorder: null,
    recMediaParts: [],
    recChunks: [],
    recStartTime: 0,
    recTimerId: null,
    recMeterRaf: null,
    // Modals & updates
    editingVoiceId: null,
    confirmCallback: null,
    pendingTokenModel: null,
    updateInfo: null,
    activeReleaseIdx: 0,
    dlEvents: null,
    topbarDlTarget: null,
    topbarDlHideTimer: null,
    windowMaximized: false,
    audioCtx: null,
    synthBusy: false,
    synthEvents: null,
    synthJobId: null,
    synthAbort: null,
    synthCancelling: false,
    synthPct: 0,
    telemetry: null,
    hwPopoverOpen: false,
    telemetryTimer: null,
  };

  const $ = (id) => document.getElementById(id);

  function postWindowCmd(cmd) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(cmd);
      return true;
    }
    return false;
  }

  function setWindowMaximizedUI(isMax) {
    state.windowMaximized = !!isMax;
    const iconEl = $("winMaxIcon");
    if (iconEl) iconEl.innerHTML = icon(state.windowMaximized ? "winRestore" : "winMax", "icon-sm");
    document.documentElement.toggleAttribute("data-window-maximized", state.windowMaximized);
  }
  window.__VIENEU_SET_MAXIMIZED__ = setWindowMaximizedUI;

  function authHeaders(extra = {}) {
    return SESSION_TOKEN ? { ...extra, "X-VieNeu-Session": SESSION_TOKEN } : { ...extra };
  }

  function apiUrl(path) {
    if (!SESSION_TOKEN) return path;
    const sep = path.includes("?") ? "&" : "?";
    return `${path}${sep}s=${encodeURIComponent(SESSION_TOKEN)}`;
  }

  async function apiFetch(path, opts = {}) {
    if (window.__VIENEU_PREVIEW_ADAPTER__) {
      return window.__VIENEU_PREVIEW_ADAPTER__.fetch(path, opts);
    }
    const resp = await fetch(path, {
      ...opts,
      headers: authHeaders(opts.headers || {}),
    });
    if (!resp.ok) {
      let msg = `Lỗi máy chủ (${resp.status})`;
      let data = null;
      try {
        data = await resp.json();
        if (data?.error?.message) msg = data.error.message;
      } catch {}
      const err = new Error(msg);
      err.status = resp.status;
      err.data = data;
      throw err;
    }
    return resp;
  }

  function formatBytes(b) {
    const n = Number(b || 0);
    if (n <= 0) return "0 MB";
    if (n >= 1024 ** 3) return `${(n / 1024 ** 3).toFixed(2)} GB`;
    if (n >= 1024 ** 2) return `${(n / 1024 ** 2).toFixed(1)} MB`;
    return `${Math.max(1, Math.round(n / 1024))} KB`;
  }

  function formatClock(sec) {
    const s = Math.max(0, Math.floor(sec || 0));
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  }

  function formatTenths(sec) {
    const s = Math.max(0, Number(sec || 0));
    const m = Math.floor(s / 60);
    const rem = s - m * 60;
    return `${String(m).padStart(2, "0")}:${rem.toFixed(1).padStart(4, "0")}`;
  }

  function formatSecLabel(sec) {
    return `${Math.max(0, Number(sec || 0)).toFixed(1)}s`;
  }

  function initials(name) {
    const parts = (name || "VN").trim().split(/\s+/);
    if (parts.length >= 2) return (parts[0][0] + parts[parts.length - 1][0]).toUpperCase();
    return (name || "VN").slice(0, 2).toUpperCase();
  }

  function esc(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function showToast(msg, kind = "info", action = null) {
    const wrap = $("toastStack");
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    const ico = kind === "success" ? "check" : kind === "error" ? "alert" : "info";
    el.innerHTML = `${icon(ico)}<div class="toast-body"><div>${esc(msg)}</div></div>`;
    if (action) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "toast-action";
      btn.textContent = action.label;
      btn.addEventListener("click", () => {
        action.onClick();
        el.remove();
      });
      el.querySelector(".toast-body").appendChild(btn);
    }
    wrap.appendChild(el);
    setTimeout(() => {
      el.style.opacity = "0";
      el.style.transform = "translateY(8px)";
      el.style.transition = "all 0.2s ease";
      setTimeout(() => el.remove(), 220);
    }, action ? 6500 : 4000);
  }

  function openModal(id) {
    const m = $(id);
    if (m) m.classList.add("open");
  }

  function closeModal(id) {
    const m = $(id);
    if (m) m.classList.remove("open");
  }

  function askConfirm(title, desc, onOk) {
    $("confirmModalTitle").textContent = title;
    $("confirmModalDesc").textContent = desc;
    state.confirmCallback = onOk;
    openModal("confirmModal");
  }

  // Theme
  function applyTheme(t) {
    state.theme = t === "light" ? "light" : "dark";
    document.documentElement.setAttribute("data-theme", state.theme);
    try { localStorage.setItem("vn_theme", state.theme); } catch {}
    $("themeIconWrap").innerHTML = icon(state.theme === "dark" ? "sun" : "moon");
    postWindowCmd(state.theme === "dark" ? "win:theme:dark" : "win:theme:light");
    drawWaveform();
    drawTrimCanvas();
  }

  // Persistent UI preferences saved to <home>/desktop_settings.json (survives ephemeral port changes)
  let prefsHydrated = false;
  let prefsSaveTimer = null;
  let prefsPendingPatch = {};

  function flushUiPrefs() {
    if (prefsSaveTimer) {
      clearTimeout(prefsSaveTimer);
      prefsSaveTimer = null;
    }
    const patch = prefsPendingPatch;
    prefsPendingPatch = {};
    if (!patch || !Object.keys(patch).length || window.__VIENEU_PREVIEW_ADAPTER__) return;
    apiFetch("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ui: patch }),
    }).catch(() => {});
  }

  function saveUiPrefs(patch, immediate = false) {
    if (!prefsHydrated || !patch || window.__VIENEU_PREVIEW_ADAPTER__) return;
    Object.assign(prefsPendingPatch, patch);
    if (immediate) {
      flushUiPrefs();
      return;
    }
    if (prefsSaveTimer) clearTimeout(prefsSaveTimer);
    prefsSaveTimer = setTimeout(flushUiPrefs, 240);
  }

  function applyPersistedUiPrefs(prefs) {
    prefsHydrated = true;
    if (!prefs || typeof prefs !== "object") return;

    if (prefs.theme === "dark" || prefs.theme === "light") {
      applyTheme(prefs.theme);
    }
    if (typeof prefs.selected_voice === "string" && prefs.selected_voice.trim()) {
      state.selectedVoice = prefs.selected_voice.trim();
      if (state.presets.length || state.customVoices.length) {
        renderVoiceSelect();
        renderSelectedVoiceCard();
        renderCustomVoices();
        renderPresetVoices();
      }
    }
    if (typeof prefs.speed === "number" && $("speedSlider")) {
      $("speedSlider").value = String(prefs.speed);
      $("speedVal").textContent = `${Number(prefs.speed).toFixed(2)}×`;
    }
    if (typeof prefs.format === "string" && $("formatSelect")) {
      $("formatSelect").value = prefs.format;
    }
    if (typeof prefs.prosody === "string" && $("prosodySelect")) {
      $("prosodySelect").value = prefs.prosody;
    }
    if (typeof prefs.style === "string" && $("styleSelect")) {
      $("styleSelect").value = prefs.style;
    }
    if (typeof prefs.emotion === "string" && prefs.emotion) {
      const found = EMOTIONS.find((x) => x.id === prefs.emotion);
      if (found) {
        state.emotion = found.id;
        $("emotionActiveLabel").textContent = found.label;
        $("emotionChips")?.querySelectorAll(".chip").forEach((c) =>
          c.classList.toggle("active", c.dataset.emotion === state.emotion)
        );
      }
    }
    if (typeof prefs.emotion_strength === "number" && $("emotionStrengthSlider")) {
      $("emotionStrengthSlider").value = String(prefs.emotion_strength);
      $("emotionStrengthVal").textContent = Number(prefs.emotion_strength).toFixed(1);
    }
    if (typeof prefs.temperature === "number" && $("tempSlider")) {
      $("tempSlider").value = String(prefs.temperature);
      $("tempVal").textContent = Number(prefs.temperature).toFixed(2);
    }
    if (typeof prefs.top_p === "number" && $("topPSlider")) {
      $("topPSlider").value = String(prefs.top_p);
      $("topPVal").textContent = Number(prefs.top_p).toFixed(2);
    }
    if (typeof prefs.top_k === "number" && $("topKInput")) {
      $("topKInput").value = String(prefs.top_k);
    }
    if (typeof prefs.repetition_penalty === "number" && $("repPenaltyInput")) {
      $("repPenaltyInput").value = String(prefs.repetition_penalty);
    }
    if (typeof prefs.max_chars === "number" && $("maxCharsInput")) {
      $("maxCharsInput").value = String(prefs.max_chars);
    }
    if (typeof prefs.clone_candidates === "number" && $("cloneCandInput")) {
      $("cloneCandInput").value = String(prefs.clone_candidates);
    }
    if (typeof prefs.nano_steps === "number" && $("nanoStepsInput")) {
      $("nanoStepsInput").value = String(prefs.nano_steps);
    }
    if (typeof prefs.nano_cfg === "number" && $("nanoCfgInput")) {
      $("nanoCfgInput").value = String(prefs.nano_cfg);
    }
    if (typeof prefs.nano_sway === "number" && $("nanoSwayInput")) {
      $("nanoSwayInput").value = String(prefs.nano_sway);
    }
  }

  // Tabs with smooth spring pill
  function moveTabIndicator() {
    const nav = $("navTabs");
    const active = nav.querySelector(".nav-tab.active");
    const ind = $("tabIndicator");
    if (!active || !ind) return;
    ind.style.width = `${active.offsetWidth}px`;
    ind.style.transform = `translateX(${active.offsetLeft - 4}px)`;
  }

  function switchTab(tab) {
    state.activeTab = tab;
    document.querySelectorAll(".nav-tab").forEach((b) => {
      const on = b.dataset.tab === tab;
      b.classList.toggle("active", on);
      b.setAttribute("aria-selected", on ? "true" : "false");
    });
    document.querySelectorAll(".view-panel").forEach((p) => {
      p.classList.toggle("active", p.id === `panel-${tab}`);
    });
    requestAnimationFrame(() => {
      moveTabIndicator();
      if (tab === "clone") drawTrimCanvas();
    });
  }

  // Audio Waveform Player Dock
  function ensureAudioCtx() {
    if (!state.audioCtx) {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (Ctx) state.audioCtx = new Ctx();
    }
    return state.audioCtx;
  }

  async function computePeaksFromBlob(blob) {
    const bars = 72;
    const out = new Float32Array(bars);
    try {
      const ctx = ensureAudioCtx();
      if (!ctx) throw new Error("no ctx");
      const ab = await blob.arrayBuffer();
      const buf = await ctx.decodeAudioData(ab.slice(0));
      const data = buf.getChannelData(0);
      const step = Math.max(1, Math.floor(data.length / bars));
      let maxPeak = 0.01;
      for (let i = 0; i < bars; i++) {
        let sum = 0;
        const start = i * step;
        const end = Math.min(data.length, start + step);
        for (let j = start; j < end; j++) sum = Math.max(sum, Math.abs(data[j]));
        out[i] = sum;
        if (sum > maxPeak) maxPeak = sum;
      }
      for (let i = 0; i < bars; i++) out[i] = Math.max(0.08, out[i] / maxPeak);
    } catch {
      for (let i = 0; i < bars; i++) out[i] = 0.18 + Math.abs(Math.sin(i * 0.45)) * 0.52;
    }
    state.waveformPeaks = out;
    drawWaveform();
  }

  function drawWaveform() {
    const canvas = $("dockWaveform");
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    const w = canvas.width;
    const h = canvas.height;
    ctx.clearRect(0, 0, w, h);
    const peaks = state.waveformPeaks;
    const audio = $("globalAudio");
    const progress = audio && audio.duration ? Math.min(1, audio.currentTime / audio.duration) : 0;
    const style = getComputedStyle(document.documentElement);
    const accent = style.getPropertyValue("--accent").trim() || "#e59a3c";
    const muted = state.theme === "light" ? "rgba(26,32,44,0.18)" : "rgba(235,232,226,0.18)";
    const bars = peaks.length;
    const gap = 3;
    const bw = Math.max(2, (w - gap * (bars - 1)) / bars);
    for (let i = 0; i < bars; i++) {
      const amp = peaks[i] || 0.08;
      const bh = Math.max(4, amp * (h - 8));
      const x = i * (bw + gap);
      const y = (h - bh) / 2;
      ctx.fillStyle = i / bars <= progress && progress > 0 ? accent : muted;
      ctx.beginPath();
      if (ctx.roundRect) ctx.roundRect(x, y, bw, bh, 2);
      else ctx.rect(x, y, bw, bh);
      ctx.fill();
    }
  }

  async function loadAndPlayTrack(track) {
    if (state.currentTrack?.url && state.currentTrack.temporary) {
      URL.revokeObjectURL(state.currentTrack.url);
    }
    state.currentTrack = track;
    const audio = $("globalAudio");
    audio.src = track.url;
    audio.playbackRate = Number($("dockRateSelect").value || 1);
    $("dockPlayBtn").disabled = false;
    $("dockDownloadBtn").disabled = false;
    $("dockTrackTitle").textContent = track.title || "Bản thu VieNeu TTS Rust";
    $("dockTrackSub").textContent = track.sub || "";
    $("dockMetrics").innerHTML = (track.metrics || [])
      .map((m) => `<span class="badge badge-mono">${esc(m)}</span>`)
      .join("");
    await computePeaksFromBlob(track.blob);
    try {
      await audio.play();
    } catch {}
  }

  function blobToBase64(blob) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        const res = String(reader.result || "");
        const idx = res.indexOf(",");
        resolve(idx >= 0 ? res.slice(idx + 1) : res);
      };
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(blob);
    });
  }

  async function saveBlobToDesktop(blob, fileName) {
    try {
      const base64_data = await blobToBase64(blob);
      const resp = await apiFetch("/api/desktop/save-file", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ file_name: fileName, base64_data }),
      });
      const data = await resp.json();
      showToast(`Đã lưu: ${data.file_name}`, "success", {
        label: "Mở thư mục",
        onClick: openDownloadsFolder,
      });
    } catch {
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = fileName;
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      showToast(`Đã tải xuống: ${fileName}`, "success");
    }
  }

  async function openDownloadsFolder() {
    try {
      await apiFetch("/api/desktop/open-downloads", { method: "POST" });
    } catch (e) {
      showToast(e.message, "error");
    }
  }

  // Hardware Telemetry Sparkline (RAM / VRAM / App RSS / CPU)
  function formatMemShort(mb) {
    const n = Math.max(0, Number(mb || 0));
    if (n >= 1024) return `${(n / 1024).toFixed(1)}G`;
    return `${Math.round(n)}M`;
  }

  function formatMemLong(mb) {
    const n = Math.max(0, Number(mb || 0));
    if (n >= 1024) return `${(n / 1024).toFixed(1)} GB`;
    return `${Math.round(n)} MB`;
  }

  function buildSmoothSparkPaths(values, width, height, padY = 2) {
    if (!values || !values.length) {
      return { lineD: "", areaD: "", lastX: width - 2, lastY: height - padY };
    }
    const pts = values.length === 1 ? [values[0], values[0]] : values;
    const innerH = Math.max(4, height - padY * 2);
    const padX = 1.5;
    const innerW = Math.max(4, width - padX * 2);
    const step = innerW / Math.max(1, pts.length - 1);
    const coords = pts.map((v, i) => {
      const clamped = Math.max(0, Math.min(100, Number(v || 0)));
      const x = padX + i * step;
      const y = padY + innerH * (1 - clamped / 100);
      return [x, y];
    });

    let lineD = `M ${coords[0][0].toFixed(1)} ${coords[0][1].toFixed(1)}`;
    for (let i = 1; i < coords.length; i++) {
      const [x0, y0] = coords[i - 1];
      const [x1, y1] = coords[i];
      const mx = (x0 + x1) / 2;
      lineD += ` C ${mx.toFixed(1)} ${y0.toFixed(1)}, ${mx.toFixed(1)} ${y1.toFixed(1)}, ${x1.toFixed(1)} ${y1.toFixed(1)}`;
    }
    const [lastX, lastY] = coords[coords.length - 1];
    const [firstX] = coords[0];
    const areaD = `${lineD} L ${lastX.toFixed(1)} ${height.toFixed(1)} L ${firstX.toFixed(1)} ${height.toFixed(1)} Z`;
    return { lineD, areaD, lastX, lastY };
  }

  function applySparkSeries(areaId, lineId, dotId, values, width, height, padY) {
    const areaEl = $(areaId);
    const lineEl = $(lineId);
    const dotEl = $(dotId);
    if (!areaEl || !lineEl || !dotEl) return;
    if (!values || !values.length) {
      areaEl.setAttribute("d", "");
      lineEl.setAttribute("d", "");
      dotEl.style.display = "none";
      return;
    }
    const { lineD, areaD, lastX, lastY } = buildSmoothSparkPaths(values, width, height, padY);
    areaEl.setAttribute("d", areaD);
    lineEl.setAttribute("d", lineD);
    dotEl.setAttribute("cx", lastX.toFixed(1));
    dotEl.setAttribute("cy", lastY.toFixed(1));
    dotEl.style.display = "";
  }

  function renderHardwareTelemetry(t) {
    if (!t) return;
    state.telemetry = t;
    const hist = Array.isArray(t.history) && t.history.length
      ? t.history
      : [{ ram_pct: t.ram_percent || 0, vram_pct: t.vram_percent ?? null, app_mb: t.app_ram_mb || 0, cpu_pct: t.cpu_percent ?? null }];

    const hasDiscreteVram = Boolean(t.gpu_available && !t.gpu_unified && typeof t.vram_used_mb === "number");
    const ramSeries = hist.map((p) => Number(p.ram_pct || 0));
    const secSeries = hasDiscreteVram
      ? hist.map((p) => Number(p.vram_pct ?? t.vram_percent ?? 0))
      : hist.some((p) => typeof p.cpu_pct === "number")
        ? hist.map((p) => Number(p.cpu_pct ?? 0))
        : [];

    // Compact topbar sparkline (50x22)
    applySparkSeries("hwMiniRamArea", "hwMiniRamLine", "hwMiniRamDot", ramSeries, 50, 22, 2.5);
    applySparkSeries("hwMiniVramArea", "hwMiniVramLine", "hwMiniVramDot", secSeries, 50, 22, 2.5);

    // Compact topbar 2-line metrics
    const ramEl = $("hwPillRam");
    if (ramEl) {
      ramEl.textContent = t.ram_total_mb > 0
        ? `RAM ${formatMemShort(t.ram_used_mb)}`
        : `RAM ${Math.round(t.ram_percent || 0)}%`;
    }
    const subEl = $("hwPillSub");
    const subDot = $("hwPillSubDot");
    if (subEl) {
      if (hasDiscreteVram) {
        subEl.textContent = `VRAM ${formatMemShort(t.vram_used_mb)}`;
        if (subDot) subDot.className = "hw-dot vram";
      } else if (t.app_ram_mb > 0) {
        subEl.textContent = `App ${formatMemShort(t.app_ram_mb)}`;
        if (subDot) subDot.className = t.gpu_unified ? "hw-dot vram" : "hw-dot app";
      } else if (typeof t.cpu_percent === "number") {
        subEl.textContent = `CPU ${Math.round(t.cpu_percent)}%`;
        if (subDot) subDot.className = "hw-dot vram";
      } else {
        subEl.textContent = `${t.device_mode || "CPU"}`;
      }
    }

    // Popover expanded sparkline (256x68) & breakdown rows
    const modeBadge = $("hwPopModeBadge");
    if (modeBadge) {
      modeBadge.textContent = t.model_loaded ? `${t.device_mode || "CPU"} · Hoạt động` : `${t.device_mode || "CPU"} · Nghỉ`;
    }
    const legSecond = $("hwPopLegSecond");
    if (legSecond) {
      legSecond.innerHTML = hasDiscreteVram
        ? `<span class="hw-dot vram"></span>VRAM`
        : `<span class="hw-dot vram"></span>CPU`;
    }

    applySparkSeries("hwDetRamArea", "hwDetRamLine", "hwDetRamDot", ramSeries, 256, 68, 5);
    applySparkSeries("hwDetSecArea", "hwDetSecLine", "hwDetSecDot", secSeries, 256, 68, 5);

    const ramPct = Math.max(0, Math.min(100, Number(t.ram_percent || 0)));
    if ($("hwPopRamVal")) {
      $("hwPopRamVal").textContent = t.ram_total_mb > 0
        ? `${formatMemLong(t.ram_used_mb)} / ${formatMemLong(t.ram_total_mb)} (${Math.round(ramPct)}%)`
        : `${Math.round(ramPct)}%`;
    }

    const appMb = Number(t.app_ram_mb || 0);
    const modelMb = Number(t.model_ram_mb || 0);
    const osCacheMb = Number(t.os_cache_ram_mb || 0);
    const appBaseMb = typeof t.app_base_ram_mb === "number"
      ? t.app_base_ram_mb
      : Math.max(0, appMb - modelMb - osCacheMb);
    const totalMb = Number(t.ram_total_mb || 0);
    const usedMb = Number(t.ram_used_mb || 0);
    const otherMb = Math.max(0, usedMb - appBaseMb - modelMb);
    const shareUsedPct = typeof t.app_share_used_pct === "number"
      ? t.app_share_used_pct
      : (usedMb > 0 ? Math.min(100, (appMb / usedMb) * 100) : 0);

    if (totalMb > 0) {
      const otherPct = Math.max(0, Math.min(100, (otherMb / totalMb) * 100));
      const basePct = appBaseMb > 0 ? Math.max(1.2, (appBaseMb / totalMb) * 100) : 0;
      const modelPct = modelMb > 0 ? Math.max(1.5, (modelMb / totalMb) * 100) : 0;
      if ($("hwSegOther")) $("hwSegOther").style.width = `${Math.min(100, otherPct).toFixed(1)}%`;
      if ($("hwSegApp")) $("hwSegApp").style.width = `${Math.min(100 - otherPct, basePct).toFixed(1)}%`;
      if ($("hwSegModel")) $("hwSegModel").style.width = `${Math.max(0, Math.min(100 - otherPct - basePct, modelPct)).toFixed(1)}%`;
    }
    if ($("hwPopAppShare")) {
      const appPctTxt = usedMb > 0 && appBaseMb > 0
        ? ` (${((appBaseMb / usedMb) * 100).toFixed(1)}%)`
        : "";
      $("hwPopAppShare").textContent = `${formatMemLong(appBaseMb)}${appPctTxt}`;
    }
    if ($("hwPopModelShare")) {
      if (t.model_loaded && modelMb > 0) {
        const totTxt = shareUsedPct >= 0.5 ? ` · Tổng ${shareUsedPct.toFixed(shareUsedPct < 10 ? 1 : 0)}%` : "";
        $("hwPopModelShare").textContent = `${formatMemLong(modelMb)}${totTxt}`;
      } else if (t.model_loaded) {
        $("hwPopModelShare").textContent = "Đang nạp";
      } else if (osCacheMb > 0) {
        $("hwPopModelShare").textContent = `Đã dọn · đệm OS ${formatMemLong(osCacheMb)}`;
      } else {
        $("hwPopModelShare").textContent = "Đã dọn (0 MB)";
      }
    }

    const vramRow = $("hwPopVramRow");
    if (vramRow) {
      if (t.gpu_available) {
        vramRow.style.display = "flex";
        const vPct = Math.max(0, Math.min(100, Number(t.vram_percent || 0)));
        if ($("hwPopVramTitle")) {
          $("hwPopVramTitle").textContent = t.gpu_unified ? "Bộ nhớ hợp nhất GPU" : "VRAM GPU";
        }
        if ($("hwPopVramVal")) {
          if (t.gpu_unified) {
            $("hwPopVramVal").textContent = `${formatMemLong(t.ram_used_mb)} / ${formatMemLong(t.ram_total_mb)}`;
          } else if (typeof t.vram_used_mb === "number" && typeof t.vram_total_mb === "number") {
            $("hwPopVramVal").textContent = `${formatMemLong(t.vram_used_mb)} / ${formatMemLong(t.vram_total_mb)} (${Math.round(vPct)}%)`;
          } else {
            $("hwPopVramVal").textContent = `${Math.round(vPct)}%`;
          }
        }
        if ($("hwPopVramBar")) $("hwPopVramBar").style.width = `${vPct.toFixed(1)}%`;
        if ($("hwPopGpuName")) {
          const util = typeof t.gpu_util_percent === "number" ? ` · GPU ${Math.round(t.gpu_util_percent)}%` : "";
          $("hwPopGpuName").textContent = `${t.gpu_name || "GPU"}${util}`;
        }
      } else {
        vramRow.style.display = "none";
      }
    }

    const cpuRow = $("hwPopCpuRow");
    if (cpuRow) {
      const hasCpu = typeof t.cpu_percent === "number";
      const cPct = hasCpu ? Math.max(0, Math.min(100, t.cpu_percent)) : 0;
      if ($("hwPopCpuVal")) {
        $("hwPopCpuVal").textContent = hasCpu
          ? `${Math.round(cPct)}% · ${t.cpu_cores || 4} luồng`
          : `${t.cpu_cores || 4} luồng`;
      }
      if ($("hwPopCpuBar")) $("hwPopCpuBar").style.width = `${cPct.toFixed(1)}%`;
    }
  }

  function setHwPopoverOpen(open) {
    state.hwPopoverOpen = !!open;
    const pop = $("hwPopover");
    const btn = $("hwMonitorBtn");
    if (pop) pop.classList.toggle("open", state.hwPopoverOpen);
    if (btn) btn.setAttribute("aria-expanded", state.hwPopoverOpen ? "true" : "false");
    if (state.hwPopoverOpen) refreshTelemetry(true);
  }

  async function refreshTelemetry(force = false) {
    if (document.hidden && !force) return;
    try {
      const url = force ? "/api/telemetry?force=1" : "/api/telemetry";
      const resp = await apiFetch(url);
      const data = await resp.json();
      renderHardwareTelemetry(data);
    } catch {}
  }

  function startTelemetryLoop() {
    refreshTelemetry(true);
    if (state.telemetryTimer) clearInterval(state.telemetryTimer);
    state.telemetryTimer = setInterval(() => {
      if (!document.hidden) refreshTelemetry(false);
    }, 2000);
  }

  // Status, Hardware Recommendation & Settings
  function renderStatus(data) {
    state.status = data;
    if (!prefsHydrated) {
      applyPersistedUiPrefs(data.preferences);
    }
    const rt = data.runtime || {};
    const st = data.storage || {};
    const hw = data.hardware || {};
    const ver = data.version || "0.2.9";

    $("settingsVersionText").textContent = `v${ver}`;
    if ($("aboutVersionText")) $("aboutVersionText").textContent = `v${ver}`;
    $("updCurrentVer").textContent = `v${ver}`;
    if (!state.updateInfo?.has_update) {
      $("versionPillText").textContent = `v${ver}`;
    }

    const dot = $("headerStatusDot");
    dot.className = "status-dot";
    let statusText = "";
    if (!rt.model_ready) {
      dot.classList.add("missing");
      statusText = "Chưa tải bộ giọng";
    } else if (rt.model_loaded) {
      dot.classList.add("warm");
      statusText = `Đang hoạt động · ${rt.device === "gpu" ? "GPU" : "CPU"}`;
    } else {
      dot.classList.add("sleep");
      statusText = rt.device === "gpu"
        ? "Sẵn sàng · GPU"
        : rt.auto_release_ram
        ? "Sẵn sàng · Tự dọn RAM"
        : "Sẵn sàng · CPU";
    }
    $("headerStatusText").textContent = statusText;
    $("brandSub").textContent = "Đọc tiếng Việt tự nhiên";
    $("studioSrBadge").textContent = `${Math.round((rt.sample_rate || 48000) / 1000)} kHz`;
    $("studioOnboardingBanner").style.display = rt.model_ready ? "none" : "flex";
    $("cloneMissingBanner").style.display = rt.clone_ready ? "none" : "flex";
    $("nanoParamsBox").style.display = rt.is_nano ? "block" : "none";

    // Hardware-aware onboarding & Tab 4 recommendation strip (Base recommended even on mainstream PCs)
    const recModelId = hw.recommended_model || "base";
    const recTitle = hw.recommended_title || "Bản Chuẩn (v3-Turbo Base)";
    const recSize = hw.recommended_size || "~520 MB";
    const recShort =
      recModelId === "base"
        ? "Bản Chuẩn"
        : recModelId === "q8"
        ? "Bản Gọn nhẹ"
        : "Bản Siêu nhẹ";
    const recReason =
      hw.recommend_reason || "Khuyên dùng Bản Chuẩn 48 kHz (~0.7 GB RAM, tự dọn bộ nhớ sau khi đọc).";
    $("onboardingDesc").textContent = recReason;
    $("quickDownloadRecLabel").textContent = `Tải ${recShort} (${recSize})`;
    $("quickDownloadRecBtn").dataset.recModel = recModelId;

    $("hwTierLabel").textContent = hw.tier_label || "Gợi ý cho máy bạn";
    $("hwRecBadge").textContent = `Khuyên dùng: ${recShort}`;
    $("hwRecReason").textContent = recReason;
    const hwBadges = [];
    if (hw.ram_total_mb) hwBadges.push(`RAM ${(hw.ram_total_mb / 1024).toFixed(0)} GB`);
    if (hw.gpu_detected) {
      hwBadges.push(hw.cuda_major ? `NVIDIA CUDA ${hw.cuda_major}` : "Có GPU tăng tốc");
    }
    $("hwSpecsBadges").innerHTML = hwBadges
      .map((b) => `<span class="badge">${esc(b)}</span>`)
      .join("");
    $("hwSpecsBadges").style.display = hwBadges.length ? "flex" : "none";

    // Deduplicated fallback notice toast (Native GPU -> ONNX -> CPU)
    if (rt.fallback_notice && rt.fallback_notice !== state.lastFallbackNotice) {
      state.lastFallbackNotice = rt.fallback_notice;
      showToast(rt.fallback_notice, "info");
    }

    // Sync compact settings modal
    const gpuReady = !!(rt.gpu_available ?? rt.gpu_compiled);
    const canDlCuda = !!(rt.can_download_cuda_runtime && !rt.cuda_runtime_ready);
    $("settingAutoRelease").checked = !!rt.auto_release_ram;
    $("settingUseGpu").disabled = !(gpuReady || canDlCuda);
    $("settingUseGpu").checked = gpuReady && rt.device === "gpu";
    $("settingGpuHint").textContent = canDlCuda
      ? "Phát hiện card NVIDIA — bật lần đầu sẽ tự tải gói hỗ trợ (~475 MB)"
      : gpuReady
      ? "Tăng tốc đọc bằng GPU (tự lùi về CPU nếu lỗi)"
      : "Chạy ổn định bằng CPU trên máy này";
    $("settingsDownloadsPath").textContent = rt.downloads_dir || "Downloads/VieNeu-TTS-Rust";
    $("releaseMemoryNowBtn").disabled = !rt.model_loaded;

    // Storage summary & count
    $("storageTotalVal").textContent = formatBytes(st.total_bytes);
    const allModels = [...(st.models || []), ...(st.custom_models || [])];
    const readyCount = allModels.filter((m) => m.ready).length;
    $("tabModelCount").textContent = readyCount;
    $("storageTotalSub").textContent = `${readyCount} gói đã tải về máy`;

    renderModels(allModels);
    if (data.download && data.download.state !== "idle") renderDownloadProgress(data.download);
  }

  async function refreshStatus() {
    try {
      const resp = await apiFetch("/api/status");
      const data = await resp.json();
      renderStatus(data);
    } catch {
      $("headerStatusText").textContent = "Mất kết nối";
    }
  }

  async function updateSettings(patch) {
    try {
      const resp = await apiFetch("/api/settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      const data = await resp.json();
      renderStatus(data);
      await refreshVoices();
      if (!data.runtime?.fallback_notice) {
        showToast("Đã cập nhật cài đặt.", "success");
      }
    } catch (e) {
      showToast(e.message, "error");
    }
  }

  // Voices
  async function refreshVoices() {
    try {
      const resp = await apiFetch("/api/voices");
      const data = await resp.json();
      state.presets = data.presets || [];
      state.customVoices = data.custom || [];
      if (!state.selectedVoice || !findVoiceById(state.selectedVoice)) {
        state.selectedVoice = data.default_voice || state.presets[0]?.name || "";
      }
      $("tabVoiceCount").textContent = state.presets.length + state.customVoices.length;
      $("presetCatalogSubtitle").textContent = `${state.presets.length} giọng tiếng Việt dựng sẵn.`;
      renderVoiceSelect();
      renderSelectedVoiceCard();
      renderCustomVoices();
      renderPresetVoices();
    } catch {}
  }

  function findVoiceById(idOrName) {
    const c = state.customVoices.find((v) => v.id === idOrName);
    if (c) return { ...c, isCustom: true };
    const p = state.presets.find((v) => v.name === idOrName || v.id === idOrName);
    if (p) return { ...p, isCustom: false };
    return null;
  }

  function renderVoiceSelect() {
    const sel = $("studioVoiceSelect");
    let html = "";
    if (state.customVoices.length) {
      html += `<optgroup label="Giọng nhân bản của bạn">`;
      html += state.customVoices
        .map((v) => `<option value="${esc(v.id)}">${esc(v.name)} (Clone)</option>`)
        .join("");
      html += `</optgroup>`;
    }
    html += `<optgroup label="Giọng tiếng Việt dựng sẵn">`;
    html += state.presets
      .map((v) => `<option value="${esc(v.name)}">${esc(v.name)} · ${esc(v.region || "VN")}</option>`)
      .join("");
    html += `</optgroup>`;
    sel.innerHTML = html;
    sel.value = state.selectedVoice;
  }

  function renderSelectedVoiceCard() {
    const v = findVoiceById(state.selectedVoice);
    if (!v) return;
    $("selectedVoiceAvatar").textContent = initials(v.name);
    $("selectedVoiceName").textContent = v.name;
    $("selectedVoiceSub").textContent = v.isCustom
      ? "Giọng của bạn"
      : `${v.gender === "female" ? "Nữ" : "Nam"}${v.region ? ` · Miền ${v.region}` : ""}`;
  }

  function renderCustomVoices() {
    const grid = $("customVoiceGrid");
    if (!state.customVoices.length) {
      grid.innerHTML = `<div class="empty-state" style="grid-column:1/-1;">Chưa có giọng tự tạo. Bấm <strong>Tạo giọng mới</strong> để thu thử trong vài giây.</div>`;
      return;
    }
    grid.innerHTML = state.customVoices
      .map((v) => {
        const active = state.selectedVoice === v.id;
        return `<div class="voice-card${active ? " selected" : ""}">
          <div class="voice-card-top">
            <div style="display:flex; gap:10px; align-items:center; min-width:0;">
              <div class="voice-avatar custom">${esc(initials(v.name))}</div>
              <div style="min-width:0;">
                <div class="voice-card-title">${esc(v.name)}</div>
                <div class="voice-card-desc">Giọng của bạn</div>
              </div>
            </div>
          </div>
          <div class="voice-card-actions">
            <button type="button" class="btn btn-secondary btn-sm" data-preview-voice="${esc(v.id)}" data-voice-name="${esc(v.name)}">
              ${icon(state.previewingVoiceId === v.id ? "spinner" : "volume", "icon-sm")}<span>Nghe thử</span>
            </button>
            <div style="display:flex; gap:4px; align-items:center;">
              <button type="button" class="btn ${active ? "btn-jade" : "btn-primary"} btn-sm" data-use-voice="${esc(v.id)}">${active ? "Đang chọn" : "Chọn"}</button>
              <button type="button" class="btn btn-ghost btn-icon-sm" data-edit-voice="${esc(v.id)}" title="Đổi tên">${icon("edit", "icon-sm")}</button>
              <button type="button" class="btn btn-ghost btn-icon-sm" data-export-voice="${esc(v.id)}" title="Xuất file">${icon("exportFile", "icon-sm")}</button>
              <button type="button" class="btn btn-ghost btn-icon-sm" data-delete-voice="${esc(v.id)}" title="Xoá">${icon("trash", "icon-sm")}</button>
            </div>
          </div>
        </div>`;
      })
      .join("");
  }

  function renderPresetVoices() {
    const q = state.filters.search.trim().toLowerCase();
    const list = state.presets.filter((v) => {
      if (state.filters.region !== "all" && v.region !== state.filters.region) return false;
      if (state.filters.gender && v.gender !== state.filters.gender) return false;
      if (state.filters.style && v.style !== state.filters.style) return false;
      if (state.filters.featured && !v.featured) return false;
      if (q) {
        const hay = `${v.name} ${v.id} ${v.description} ${(v.aliases || []).join(" ")}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
    const grid = $("presetVoiceGrid");
    if (!list.length) {
      grid.innerHTML = `<div class="empty-state" style="grid-column:1/-1;">Không tìm thấy giọng phù hợp.</div>`;
      return;
    }
    grid.innerHTML = list
      .map((v) => {
        const active = state.selectedVoice === v.name;
        const previewing = state.previewingVoiceId === v.name;
        const avatarCls = v.gender === "female" ? "voice-avatar female" : "voice-avatar";
        const shortTag = `${v.gender === "female" ? "Nữ" : "Nam"}${v.region ? ` · Miền ${v.region}` : ""}`;
        return `<div class="voice-card${active ? " selected" : ""}">
          <div class="voice-card-top">
            <div style="display:flex; gap:10px; align-items:center; min-width:0;">
              <div class="${avatarCls}">${esc(initials(v.name))}</div>
              <div style="min-width:0;">
                <div class="voice-card-title">${esc(v.name)} ${v.featured ? `<span style="color:var(--accent)">★</span>` : ""}</div>
                <div class="voice-card-desc">${esc(shortTag)}</div>
              </div>
            </div>
          </div>
          <div class="voice-card-actions">
            <button type="button" class="btn btn-secondary btn-sm" data-preview-voice="${esc(v.name)}" data-voice-name="${esc(v.name)}">
              ${icon(previewing ? "spinner" : "volume", "icon-sm")}<span>Nghe thử</span>
            </button>
            <button type="button" class="btn ${active ? "btn-jade" : "btn-primary"} btn-sm" data-use-voice="${esc(v.name)}">
              ${active ? "Đang chọn" : "Chọn"}
            </button>
          </div>
        </div>`;
      })
      .join("");
  }

  async function previewVoice(voiceId, displayName) {
    const sample = ($("previewSampleInput").value || "Xin chào, rất vui được trò chuyện cùng bạn.").trim();
    const cacheKey = `${voiceId}::${sample}`;
    if (state.previewCache.has(cacheKey)) {
      const c = state.previewCache.get(cacheKey);
      await loadAndPlayTrack({
        blob: c.blob,
        url: URL.createObjectURL(c.blob),
        temporary: true,
        title: `Nghe thử · ${displayName}`,
        sub: sample.slice(0, 56),
        fileName: `${voiceId}_preview.wav`,
        metrics: c.metrics,
      });
      return;
    }
    state.previewingVoiceId = voiceId;
    renderCustomVoices();
    renderPresetVoices();
    try {
      const resp = await apiFetch("/api/synthesize", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ input: sample, voice: voiceId, response_format: "wav" }),
      });
      const blob = await resp.blob();
      const metrics = [];
      const secs = resp.headers.get("x-audio-seconds");
      if (secs) metrics.push(`${Number(secs).toFixed(1)}s`);
      state.previewCache.set(cacheKey, { blob, metrics });
      await loadAndPlayTrack({
        blob,
        url: URL.createObjectURL(blob),
        temporary: true,
        title: `Nghe thử · ${displayName}`,
        sub: sample.slice(0, 56),
        fileName: `${voiceId}_preview.wav`,
        metrics,
      });
      refreshStatus();
    } catch (e) {
      showToast(e.message, "error");
    } finally {
      state.previewingVoiceId = null;
      renderCustomVoices();
      renderPresetVoices();
    }
  }

  // Synthesize TTS
  function updateComposerStats() {
    const text = $("ttsTextInput").value || "";
    const chars = text.length;
    const words = text.trim() ? text.trim().split(/\s+/).length : 0;
    const estSec = Math.max(0, Math.round(words / 3.4));
    $("charCounter").textContent = `${chars} ký tự`;
    $("estDuration").textContent = `~${estSec} giây`;
  }

  function ensureSynthEvents() {
    if (window.__VIENEU_PREVIEW_ADAPTER__ || state.synthEvents) return;
    try {
      const es = new EventSource(apiUrl("/api/synthesize/events"));
      es.onmessage = (ev) => {
        try {
          const snap = JSON.parse(ev.data);
          renderSynthButtonProgress(snap);
        } catch {}
      };
      es.onerror = () => {
        try {
          es.close();
        } catch {}
        state.synthEvents = null;
        if (state.synthBusy) {
          setTimeout(ensureSynthEvents, 1200);
        }
      };
      state.synthEvents = es;
    } catch {}
  }

  // Basalt-inspired Hexagonal Ember Lattice + Forward-Pass Sweep + Neural Sparks & Ripples
  const SynthBasaltFX = (() => {
    let raf = 0;
    let active = false;
    let cancelling = false;
    let targetProg = 0.04;
    let curProg = 0.04;
    let lastTs = 0;
    let elapsed = 0;
    let W = 0;
    let H = 0;
    let cells = [];
    let heat = null;
    let spark = null;
    let ripples = [];
    const R = 5.4;

    function emberColor(v, isCancelling, isLight) {
      const t = Math.max(0, Math.min(1, v));
      if (isCancelling) {
        const l = isLight ? 46 + t * 14 : 44 + t * 18;
        return `hsl(4, 84%, ${l.toFixed(0)}%)`;
      }
      const h = 14 + t * 28; // deep ember -> amber -> molten gold
      const s = isLight ? 84 + t * 12 : 88 + t * 12;
      const l = isLight ? 42 + t * 16 : 36 + t * 34;
      return `hsl(${h.toFixed(0)}, ${s.toFixed(0)}%, ${l.toFixed(0)}%)`;
    }

    function drawHex(g, x, y, r) {
      g.beginPath();
      for (let k = 0; k < 6; k++) {
        const a = (Math.PI / 3) * k - Math.PI / 2;
        const px = x + Math.cos(a) * r;
        const py = y + Math.sin(a) * r;
        if (k === 0) g.moveTo(px, py);
        else g.lineTo(px, py);
      }
      g.closePath();
    }

    function rebuildGrid(cv) {
      const rect = cv.getBoundingClientRect();
      const nw = Math.max(120, Math.round(rect.width));
      const nh = Math.max(36, Math.round(rect.height));
      if (nw === W && nh === H && cells.length) return;
      W = nw;
      H = nh;
      const dpr = Math.min(2, window.devicePixelRatio || 1);
      cv.width = Math.round(W * dpr);
      cv.height = Math.round(H * dpr);
      cv.getContext("2d").setTransform(dpr, 0, 0, dpr, 0, 0);

      const sx = R * 1.732 + 1.8;
      const sy = R * 1.5 + 1.6;
      const cols = Math.ceil(W / sx) + 2;
      const rows = Math.ceil(H / sy) + 2;
      const next = [];
      for (let row = 0; row < rows; row++) {
        const y = row * sy + R * 0.55;
        for (let col = 0; col < cols; col++) {
          const x = col * sx + (row % 2 ? sx * 0.5 : 0);
          if (x < -R || x > W + R || y < -R || y > H + R) continue;
          next.push({ x, y, nx: Math.max(0, Math.min(1, x / W)), phase: (col * 0.53 + row * 1.17) });
        }
      }
      cells = next;
      heat = new Float32Array(cells.length);
      spark = new Float32Array(cells.length);
      ripples = [];
    }

    function frame(now) {
      raf = 0;
      const cv = $("synthBasaltCanvas");
      if (!active || !cv) return;
      if (document.hidden) {
        lastTs = now;
        raf = requestAnimationFrame(frame);
        return;
      }
      const dt = Math.min(0.08, Math.max(0.001, (now - lastTs) / 1000));
      if (dt < 0.02) {
        raf = requestAnimationFrame(frame);
        return;
      }
      lastTs = now;
      elapsed += dt;
      rebuildGrid(cv);

      curProg += (targetProg - curProg) * (1 - Math.exp(-dt * 9));
      const g = cv.getContext("2d");
      g.clearRect(0, 0, W, H);

      const isLight = state.theme === "light";
      const reduced = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      const cool = 1 - Math.exp(-dt * 2.8);
      const sparkCool = 1 - Math.exp(-dt * 4.8);
      const sweepPos = (elapsed * 0.65) % 1;

      // 1) Subtle carved basalt stone lattice across entire button
      g.lineWidth = 0.75;
      g.strokeStyle = isLight ? "hsla(24, 20%, 28%, 0.13)" : "hsla(34, 24%, 82%, 0.09)";
      for (let i = 0; i < cells.length; i++) {
        const c = cells[i];
        drawHex(g, c.x, c.y, R * 0.92);
        g.stroke();
      }

      // 2) Living ember cells, forward-pass sweep & neural sparks left of progress frontier
      for (let i = 0; i < cells.length; i++) {
        const c = cells[i];
        const distFrontier = Math.abs(c.nx - curProg);
        let targetH = 0;
        if (c.nx <= curProg + 0.03) {
          const wave = 0.5 + 0.5 * Math.sin(c.x * 0.055 - elapsed * 3.4 + c.phase);
          const sweepDist = Math.abs((c.nx / Math.max(0.08, curProg)) - sweepPos);
          const sweepBoost = sweepDist < 0.16 ? (1 - sweepDist / 0.16) * 0.42 : 0;
          const frontierBoost = distFrontier < 0.075 ? (1 - distFrontier / 0.075) * 0.62 : 0;
          targetH = Math.min(1, 0.22 + wave * 0.24 + sweepBoost + frontierBoost);
        }

        let h = heat[i];
        h = targetH > h ? h + (targetH - h) * Math.min(1, dt * 11) : h + (targetH - h) * cool;
        heat[i] = h;

        let s = spark[i] * (1 - sparkCool);
        if (!reduced && !cancelling && c.nx <= curProg + 0.04) {
          const nearEdge = distFrontier < 0.09 ? 3.2 : 1.0;
          if (Math.random() < dt * 0.55 * nearEdge) {
            s = 1;
            if (ripples.length < 7 && (distFrontier < 0.12 || Math.random() < 0.22)) {
              ripples.push({ x: c.x, y: c.y, a: 0 });
            }
          }
        }
        spark[i] = s;

        const v = Math.max(h, s * 0.92);
        if (v < 0.04) continue;

        const col = emberColor(0.24 + 0.68 * Math.min(1, h + s * 0.48), cancelling, isLight);
        g.globalCompositeOperation = "source-over";
        g.globalAlpha = Math.min(isLight ? 0.56 : 0.72, v * (isLight ? 0.66 : 0.85));
        g.fillStyle = col;
        drawHex(g, c.x, c.y, R * 0.94);
        g.fill();

        if (!isLight) g.globalCompositeOperation = "lighter";
        if (s > 0.28) {
          g.globalAlpha = (s - 0.28) * (isLight ? 0.55 : 0.85);
          g.fillStyle = emberColor(0.95, cancelling, isLight);
          drawHex(g, c.x, c.y, R * 0.48);
          g.fill();
        }
        if (v > 0.58) {
          g.globalAlpha = (v - 0.58) * (isLight ? 0.18 : 0.28);
          g.fillStyle = col;
          drawHex(g, c.x, c.y, R * 1.75);
          g.fill();
        }
      }

      // 3) Expanding hexagonal ember ripples (~0.85 s fade)
      if (!isLight) g.globalCompositeOperation = "lighter";
      g.lineWidth = 1;
      ripples = ripples.filter((r) => (r.a += dt / 0.85) < 1);
      for (const r of ripples) {
        g.globalAlpha = (isLight ? 0.34 : 0.42) * (1 - r.a) * (1 - r.a);
        g.strokeStyle = emberColor(0.72 + 0.24 * (1 - r.a), cancelling, isLight);
        drawHex(g, r.x, r.y, R * (1.05 + r.a * 2.25));
        g.stroke();
      }
      g.globalAlpha = 1;
      g.globalCompositeOperation = "source-over";

      raf = requestAnimationFrame(frame);
    }

    return {
      start(initPct = 4) {
        active = true;
        cancelling = false;
        targetProg = Math.max(0.04, Math.min(1, initPct / 100));
        curProg = targetProg;
        elapsed = 0;
        W = 0;
        H = 0;
        ripples = [];
        lastTs = performance.now();
        if (!raf) raf = requestAnimationFrame(frame);
      },
      setProgress(pct) {
        targetProg = Math.max(0.04, Math.min(1, Number(pct || 0) / 100));
      },
      setCancelling(on) {
        cancelling = !!on;
      },
      stop() {
        active = false;
        cancelling = false;
        if (raf) {
          cancelAnimationFrame(raf);
          raf = 0;
        }
        const cv = $("synthBasaltCanvas");
        if (cv) {
          const ctx = cv.getContext("2d");
          if (ctx) ctx.clearRect(0, 0, cv.width, cv.height);
        }
        ripples = [];
      },
    };
  })();

  function renderSynthButtonProgress(snapOrPct, stageOverride) {
    if (!state.synthBusy) return;
    let pct = state.synthPct;
    let stage = "";
    let snapState = "running";
    if (typeof snapOrPct === "object" && snapOrPct !== null) {
      if (snapOrPct.job_id && state.synthJobId && snapOrPct.job_id !== state.synthJobId) {
        return;
      }
      snapState = snapOrPct.state || "running";
      if (typeof snapOrPct.percent === "number" && Number.isFinite(snapOrPct.percent)) {
        pct = snapOrPct.percent;
      }
      stage = snapOrPct.stage || "";
    } else if (typeof snapOrPct === "number" && Number.isFinite(snapOrPct)) {
      pct = snapOrPct;
      stage = stageOverride || "";
    }

    if (snapState === "cancelled" || state.synthCancelling) {
      const grp = $("synthBtnGroup");
      if (grp) grp.classList.add("is-cancelling");
      SynthBasaltFX.setCancelling(true);
      $("synthBtnLabel").textContent = "Đang huỷ";
      return;
    }

    const clamped = Math.max(state.synthPct, Math.max(0, Math.min(100, pct)));
    state.synthPct = clamped;
    SynthBasaltFX.setProgress(clamped);
    const fill = $("synthBtnFill");
    if (fill) fill.style.width = `${clamped.toFixed(1)}%`;
    const pctEl = $("synthBtnPct");
    if (pctEl) pctEl.textContent = `${Math.round(clamped)}%`;
    if (stage) {
      $("synthBtnLabel").textContent = stage.replace(/[…\.]+$/u, "").trim();
    }
  }

  function resetSynthButtonUI() {
    SynthBasaltFX.stop();
    state.synthBusy = false;
    state.synthJobId = null;
    state.synthAbort = null;
    state.synthCancelling = false;
    state.synthPct = 0;
    const grp = $("synthBtnGroup");
    if (grp) grp.classList.remove("is-busy", "is-cancelling");
    $("synthesizeBtn").disabled = false;
    $("synthBtnIcon").innerHTML = icon("play", "icon-sm");
    $("synthBtnLabel").textContent = "Đọc ngay";
    const pctEl = $("synthBtnPct");
    if (pctEl) pctEl.textContent = "0%";
    const fill = $("synthBtnFill");
    if (fill) fill.style.width = "0%";
    const cancelBtn = $("cancelSynthBtn");
    if (cancelBtn) cancelBtn.disabled = false;
    const cancelLabel = $("cancelSynthLabel");
    if (cancelLabel) cancelLabel.textContent = "Huỷ";
  }

  async function cancelActiveSynth() {
    if (!state.synthBusy || state.synthCancelling) return;
    state.synthCancelling = true;
    SynthBasaltFX.setCancelling(true);
    const jobId = state.synthJobId;
    const grp = $("synthBtnGroup");
    if (grp) grp.classList.add("is-cancelling");
    const cancelBtn = $("cancelSynthBtn");
    if (cancelBtn) cancelBtn.disabled = true;
    const cancelLabel = $("cancelSynthLabel");
    if (cancelLabel) cancelLabel.textContent = "Đang huỷ";
    $("synthBtnLabel").textContent = "Đang huỷ";

    try {
      await apiFetch("/api/synthesize/cancel", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ job_id: jobId }),
      });
    } catch {}

    if (state.synthAbort) {
      try {
        state.synthAbort.abort();
      } catch {}
    }
  }

  async function synthesizeMain() {
    if (state.synthBusy) return;
    const text = $("ttsTextInput").value.trim();
    if (!text) return showToast("Hãy nhập văn bản trước.", "error");

    const jobId = `synth-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    const controller = new AbortController();
    state.synthBusy = true;
    state.synthJobId = jobId;
    state.synthAbort = controller;
    state.synthCancelling = false;
    state.synthPct = 4;

    ensureSynthEvents();

    const grp = $("synthBtnGroup");
    if (grp) grp.classList.add("is-busy");
    $("synthesizeBtn").disabled = true;
    const cancelBtn = $("cancelSynthBtn");
    if (cancelBtn) cancelBtn.disabled = false;
    const cancelLabel = $("cancelSynthLabel");
    if (cancelLabel) cancelLabel.textContent = "Huỷ";
    $("synthBtnLabel").textContent = "Đang chuẩn bị";
    const pctEl = $("synthBtnPct");
    if (pctEl) pctEl.textContent = "4%";
    const fill = $("synthBtnFill");
    if (fill) fill.style.width = "4%";
    SynthBasaltFX.start(4);

    try {
      const format = $("formatSelect").value || "wav";
      const seedRaw = $("seedInput").value.trim();
      const payload = {
        input: text,
        voice: state.selectedVoice,
        response_format: format,
        speed: Number($("speedSlider").value || 1),
        prosody: $("prosodySelect").value,
        style: $("styleSelect").value,
        emotion: state.emotion,
        emotion_strength: Number($("emotionStrengthSlider").value || 1),
        temperature: Number($("tempSlider").value || 0.8),
        top_p: Number($("topPSlider").value || 0.95),
        top_k: Number($("topKInput").value || 25),
        repetition_penalty: Number($("repPenaltyInput").value || 1.2),
        max_chars: Number($("maxCharsInput").value || 180),
        clone_candidates: Number($("cloneCandInput").value || 4),
        nano_steps: Number($("nanoStepsInput").value || 16),
        nano_cfg: Number($("nanoCfgInput").value || 1.5),
        nano_sway: Number($("nanoSwayInput").value || -1.0),
        seed: seedRaw ? Number(seedRaw) : null,
        job_id: jobId,
        track_progress: true,
      };
      const resp = await apiFetch("/api/synthesize", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
        signal: controller.signal,
      });
      renderSynthButtonProgress(100, "Hoàn tất");
      const blob = await resp.blob();
      if (state.synthCancelling) {
        showToast("Đã huỷ tạo giọng.", "info");
        return;
      }
      const secs = resp.headers.get("x-audio-seconds") || "";
      const vObj = findVoiceById(state.selectedVoice);
      const voiceLabel = vObj ? vObj.name : state.selectedVoice;
      const ext = format === "opus" ? "ogg" : format === "aac" ? "m4a" : format;
      const fileName = `vieneu_${Date.now()}.${ext}`;
      const metrics = [];
      if (secs) metrics.push(`${Number(secs).toFixed(1)}s`);

      const take = {
        id: String(Date.now()),
        title: `${voiceLabel} · ${text.slice(0, 40)}${text.length > 40 ? "…" : ""}`,
        sub: `${new Date().toLocaleTimeString("vi-VN")} · ${format.toUpperCase()}`,
        blob,
        fileName,
        metrics,
      };
      state.history.unshift(take);
      renderHistory();
      await loadAndPlayTrack({
        ...take,
        url: URL.createObjectURL(blob),
        temporary: true,
      });
      refreshStatus();
    } catch (e) {
      const wasCancelled =
        state.synthCancelling ||
        e?.name === "AbortError" ||
        Boolean(e?.data?.cancelled) ||
        Boolean(e?.data?.error?.cancelled);
      if (wasCancelled) {
        showToast("Đã huỷ tạo giọng.", "info");
      } else {
        showToast(e.message, "error");
      }
    } finally {
      resetSynthButtonUI();
    }
  }

  function renderHistory() {
    const list = $("historyList");
    $("clearHistoryBtn").style.display = state.history.length ? "inline-flex" : "none";
    if (!state.history.length) {
      list.innerHTML = `<div class="empty-state">Chưa có bản thu nào.</div>`;
      return;
    }
    list.innerHTML = state.history
      .map(
        (t) => `<div class="history-item">
          <button type="button" class="btn btn-secondary btn-icon-sm" data-play-take="${esc(t.id)}" title="Phát lại">${icon("play", "icon-sm")}</button>
          <div style="flex:1; min-width:0;">
            <div class="history-text">${esc(t.title)}</div>
            <div class="history-sub">${esc(t.sub)}${t.metrics.length ? ` · ${esc(t.metrics.join(" · "))}` : ""}</div>
          </div>
          <button type="button" class="btn btn-ghost btn-icon-sm" data-save-take="${esc(t.id)}" title="Lưu file">${icon("download", "icon-sm")}</button>
        </div>`
      )
      .join("");
  }

  async function inspectG2p() {
    const text = $("ttsTextInput").value.trim();
    if (!text) return showToast("Hãy nhập văn bản trước.", "error");
    try {
      const resp = await apiFetch("/api/g2p", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          input: text,
          prosody: $("prosodySelect").value,
          style: $("styleSelect").value,
          emotion: state.emotion,
          emotion_strength: Number($("emotionStrengthSlider").value || 1),
          max_chars: Number($("maxCharsInput").value || 180),
        }),
      });
      const data = await resp.json();
      const chunks = data.chunks || [];
      $("g2pPanel").style.display = "block";
      $("g2pMetaDesc").textContent = `Chia thành ${chunks.length} câu đọc.`;
      $("g2pChunksContainer").innerHTML = chunks
        .map(
          (c, idx) => `<div class="g2p-chunk">
            <div style="display:flex; gap:6px; flex-wrap:wrap; margin-bottom:6px; align-items:center;">
              <span class="badge badge-mono">Câu ${idx + 1}</span>
              <span class="badge">${c.syllables} từ · nghỉ ${Number(c.gap_secs || 0).toFixed(1)}s</span>
            </div>
            <div style="font-size:13.5px;">${esc(c.normalized)}</div>
          </div>`
        )
        .join("");
    } catch (e) {
      showToast(e.message, "error");
    }
  }

  // =========================================================================
  // Voice Cloning: Direct Microphone Recording + Drag-Handle Waveform Trimmer
  // =========================================================================

  function encodeFloatToWav16(pcmFloat, sampleRate, fadeMs = 0) {
    const n = pcmFloat.length;
    const fadeSamples = Math.min(Math.floor(n / 4), Math.round((fadeMs / 1000) * sampleRate));
    const dataLen = n * 2;
    const buf = new ArrayBuffer(44 + dataLen);
    const v = new DataView(buf);
    const writeStr = (off, s) => {
      for (let i = 0; i < s.length; i++) v.setUint8(off + i, s.charCodeAt(i));
    };
    writeStr(0, "RIFF");
    v.setUint32(4, 36 + dataLen, true);
    writeStr(8, "WAVE");
    writeStr(12, "fmt ");
    v.setUint32(16, 16, true);
    v.setUint16(20, 1, true);
    v.setUint16(22, 1, true);
    v.setUint32(24, sampleRate, true);
    v.setUint32(28, sampleRate * 2, true);
    v.setUint16(32, 2, true);
    v.setUint16(34, 16, true);
    writeStr(36, "data");
    v.setUint32(40, dataLen, true);
    let p = 44;
    for (let i = 0; i < n; i++, p += 2) {
      let s = pcmFloat[i];
      if (fadeSamples > 0) {
        if (i < fadeSamples) s *= 0.5 * (1 - Math.cos((Math.PI * i) / fadeSamples));
        else if (i >= n - fadeSamples) {
          const k = n - 1 - i;
          s *= 0.5 * (1 - Math.cos((Math.PI * k) / fadeSamples));
        }
      }
      s = Math.max(-1, Math.min(1, s));
      v.setInt16(p, s < 0 ? s * 0x8000 : s * 0x7fff, true);
    }
    return new Blob([buf], { type: "audio/wav" });
  }

  function encodeMonoWav16(chunks, sampleRate) {
    let total = 0;
    for (const c of chunks) total += c.length;
    const pcm = new Float32Array(total);
    let offset = 0;
    for (const c of chunks) {
      pcm.set(c, offset);
      offset += c.length;
    }
    return encodeFloatToWav16(pcm, sampleRate, 0);
  }

  /**
   * Analyzes 50 ms windows to find the cleanest, highest-speech-density segment
   * between 3.8s and 8.0s (sweet spot ~6.2s), avoiding outer silence and clipped peaks.
   */
  function suggestBestCloneSegment(samples, sampleRate) {
    const dur = samples.length / sampleRate;
    if (dur <= 0.1) return { start: 0, end: dur };
    if (dur <= 8.0) return { start: 0, end: dur };

    const winLen = Math.max(1, Math.floor(sampleRate * 0.05));
    const nWin = Math.floor(samples.length / winLen);
    if (nWin < 10) return { start: 0, end: Math.min(dur, 6.2) };

    const rms = new Float32Array(nWin);
    const clip = new Float32Array(nWin);
    let maxRms = 1e-6;
    for (let i = 0; i < nWin; i++) {
      let sumSq = 0;
      let clipCnt = 0;
      const s0 = i * winLen;
      for (let j = 0; j < winLen; j++) {
        const x = samples[s0 + j];
        sumSq += x * x;
        if (Math.abs(x) > 0.985) clipCnt++;
      }
      const r = Math.sqrt(sumSq / winLen);
      rms[i] = r;
      clip[i] = clipCnt / winLen;
      if (r > maxRms) maxRms = r;
    }

    // Trim outer silence (-32 dB below peak RMS)
    const silThresh = maxRms * 0.025;
    let firstActive = 0;
    let lastActive = nWin - 1;
    while (firstActive < nWin - 1 && rms[firstActive] < silThresh) firstActive++;
    while (lastActive > firstActive && rms[lastActive] < silThresh) lastActive--;
    if ((lastActive - firstActive) * 0.05 <= 8.0) {
      const start = Math.max(0, firstActive * 0.05 - 0.1);
      const end = Math.min(dur, (lastActive + 1) * 0.05 + 0.12);
      return { start, end: Math.max(end, Math.min(dur, start + 1.0)) };
    }

    const speechThresh = maxRms * 0.14;
    const minW = Math.max(10, Math.floor(4.0 / 0.05));
    const maxW = Math.min(lastActive - firstActive + 1, Math.floor(8.0 / 0.05));
    const prefSec = 6.2;

    let bestScore = -1e9;
    let bestStart = firstActive;
    let bestEnd = Math.min(lastActive, firstActive + Math.floor(prefSec / 0.05));

    const lengths = [];
    for (let len = minW; len <= maxW; len += 8) lengths.push(len);
    if (!lengths.includes(maxW)) lengths.push(maxW);

    for (const len of lengths) {
      const lenSec = len * 0.05;
      const durBonus = 1.0 - Math.abs(lenSec - prefSec) * 0.08;
      for (let s = firstActive; s + len <= lastActive + 1; s += 2) {
        const e = s + len;
        let activeCount = 0;
        let energySum = 0;
        let clipPenalty = 0;
        for (let k = s; k < e; k++) {
          if (rms[k] >= speechThresh) activeCount++;
          energySum += rms[k] / maxRms;
          clipPenalty += clip[k] * 4.0;
        }
        const activity = activeCount / len;
        const avgEnergy = energySum / len;
        // Prefer quiet breath/gap boundaries so cuts don't chop mid-syllable
        const edgeQuiet =
          (1.0 - Math.min(1, rms[s] / maxRms)) * 0.28 +
          (1.0 - Math.min(1, rms[e - 1] / maxRms)) * 0.28;
        const score = activity * 1.6 + avgEnergy * 0.8 + edgeQuiet + durBonus * 0.45 - clipPenalty;
        if (score > bestScore) {
          bestScore = score;
          bestStart = s;
          bestEnd = e;
        }
      }
    }

    return {
      start: Math.max(0, bestStart * 0.05),
      end: Math.min(dur, bestEnd * 0.05),
    };
  }

  function computeTrimPeaks(samples, buckets = 260) {
    const out = new Float32Array(buckets);
    const step = Math.max(1, Math.floor(samples.length / buckets));
    let maxP = 0.01;
    for (let i = 0; i < buckets; i++) {
      let peak = 0;
      const s0 = i * step;
      const s1 = Math.min(samples.length, s0 + step);
      for (let j = s0; j < s1; j++) {
        const a = Math.abs(samples[j]);
        if (a > peak) peak = a;
      }
      out[i] = peak;
      if (peak > maxP) maxP = peak;
    }
    for (let i = 0; i < buckets; i++) out[i] = Math.max(0.05, out[i] / maxP);
    return out;
  }

  function stopTrimPreview() {
    if (state.trimPlaySource) {
      try {
        state.trimPlaySource.stop();
      } catch {}
      state.trimPlaySource = null;
    }
    cancelAnimationFrame(state.trimPlayRaf);
    state.trimPlaying = false;
    $("trimPlayIcon").innerHTML = icon("play", "icon-sm");
    $("trimPlayLabel").textContent = "Nghe đoạn cắt";
    drawTrimCanvas();
  }

  function toggleTrimPreview() {
    if (!state.cloneAudioBuffer) return;
    if (state.trimPlaying) {
      stopTrimPreview();
      return;
    }
    const ctx = ensureAudioCtx();
    if (!ctx) return;
    if (ctx.state === "suspended") ctx.resume().catch(() => {});
    const start = Math.max(0, Math.min(state.cloneDuration, state.trimStart));
    const end = Math.max(start + 0.1, Math.min(state.cloneDuration, state.trimEnd));
    const dur = end - start;
    const src = ctx.createBufferSource();
    src.buffer = state.cloneAudioBuffer;
    src.connect(ctx.destination);
    state.trimPlaySource = src;
    state.trimPlayStartedAt = ctx.currentTime;
    state.trimPlayOffset = start;
    state.trimPlaying = true;
    $("trimPlayIcon").innerHTML = icon("stop", "icon-sm");
    $("trimPlayLabel").textContent = "Dừng nghe";
    src.onended = () => {
      if (state.trimPlaySource === src) stopTrimPreview();
    };
    src.start(0, start, dur);
    const tick = () => {
      if (!state.trimPlaying) return;
      drawTrimCanvas();
      state.trimPlayRaf = requestAnimationFrame(tick);
    };
    tick();
  }

  function updateTrimReadout() {
    const dur = Math.max(0, state.trimEnd - state.trimStart);
    $("trimRangeText").textContent = `${formatSecLabel(state.trimStart)} → ${formatSecLabel(state.trimEnd)}`;
    $("trimDurationText").textContent = formatSecLabel(dur);
    const badge = $("trimQualityBadge");
    if (dur >= 3.5 && dur <= 10.0) {
      badge.className = "badge badge-jade";
      badge.textContent = "Độ dài đẹp";
    } else if (dur < 3.5) {
      badge.className = "badge badge-warn";
      badge.textContent = "Hơi ngắn";
    } else {
      badge.className = "badge badge-accent";
      badge.textContent = "Hơi dài";
    }
  }

  function drawTrimCanvas() {
    const canvas = $("cloneTrimCanvas");
    if (!canvas || !state.cloneTrimPeaks || state.cloneDuration <= 0) return;
    const dpr = Math.max(1, window.devicePixelRatio || 1);
    const rect = canvas.getBoundingClientRect();
    const cssW = Math.max(240, rect.width || canvas.width || 720);
    const cssH = 116;
    if (canvas.width !== Math.round(cssW * dpr) || canvas.height !== Math.round(cssH * dpr)) {
      canvas.width = Math.round(cssW * dpr);
      canvas.height = Math.round(cssH * dpr);
    }
    const ctx = canvas.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, cssW, cssH);

    const style = getComputedStyle(document.documentElement);
    const accent = style.getPropertyValue("--accent").trim() || "#e59a3c";
    const jade = style.getPropertyValue("--jade").trim() || "#2ab684";
    const mutedBar = state.theme === "light" ? "rgba(26,32,44,0.16)" : "rgba(235,232,226,0.14)";
    const rulerColor = state.theme === "light" ? "rgba(26,32,44,0.45)" : "rgba(235,232,226,0.42)";
    const shadeBg = state.theme === "light" ? "rgba(26,32,44,0.08)" : "rgba(0,0,0,0.42)";

    const rulerH = 20;
    const waveTop = rulerH + 4;
    const waveH = cssH - waveTop - 8;
    const dur = state.cloneDuration;
    const xOf = (t) => (t / dur) * cssW;

    const sx = xOf(state.trimStart);
    const ex = xOf(state.trimEnd);

    // Dim excluded regions
    ctx.fillStyle = shadeBg;
    ctx.fillRect(0, waveTop, sx, waveH + 4);
    ctx.fillRect(ex, waveTop, cssW - ex, waveH + 4);

    // Highlight active selection
    ctx.fillStyle = state.theme === "light" ? "rgba(220,120,24,0.10)" : "rgba(229,154,60,0.11)";
    ctx.fillRect(sx, waveTop, Math.max(0, ex - sx), waveH + 4);

    // Draw dashed bracket for auto-recommended segment
    const rsx = xOf(state.recommendedStart);
    const rex = xOf(state.recommendedEnd);
    ctx.save();
    ctx.strokeStyle = jade;
    ctx.globalAlpha = 0.65;
    ctx.lineWidth = 1.5;
    ctx.setLineDash([4, 3]);
    ctx.strokeRect(rsx + 1, waveTop + 1, Math.max(2, rex - rsx - 2), waveH + 2);
    ctx.restore();

    // Waveform bars
    const peaks = state.cloneTrimPeaks;
    const bars = peaks.length;
    const gap = 1.2;
    const bw = Math.max(1.2, (cssW - gap * (bars - 1)) / bars);
    for (let i = 0; i < bars; i++) {
      const t = ((i + 0.5) / bars) * dur;
      const inSel = t >= state.trimStart && t <= state.trimEnd;
      const bh = Math.max(3, peaks[i] * (waveH - 6));
      const x = i * (bw + gap);
      const y = waveTop + (waveH - bh) / 2;
      ctx.fillStyle = inSel ? accent : mutedBar;
      ctx.fillRect(x, y, bw, bh);
    }

    // Time ruler
    ctx.fillStyle = rulerColor;
    ctx.font = '10px "JetBrains Mono", ui-monospace, monospace';
    const step = dur <= 10 ? 1 : dur <= 25 ? 2 : dur <= 60 ? 5 : 10;
    for (let t = 0; t <= dur; t += step) {
      const x = xOf(t);
      ctx.fillRect(x, rulerH - 5, 1, 5);
      if (x < cssW - 26) ctx.fillText(`${t}s`, x + 3, 12);
    }

    // Draggable handles
    const drawHandle = (x, alignLeft) => {
      const hw = 10;
      const hx = alignLeft ? Math.max(0, x - hw / 2) : Math.min(cssW - hw, x - hw / 2);
      ctx.fillStyle = accent;
      ctx.fillRect(x - 1.5, waveTop - 2, 3, waveH + 6);
      ctx.beginPath();
      if (ctx.roundRect) ctx.roundRect(hx, waveTop + waveH / 2 - 18, hw, 36, 4);
      else ctx.rect(hx, waveTop + waveH / 2 - 18, hw, 36);
      ctx.fill();
      ctx.fillStyle = "#181410";
      ctx.fillRect(hx + 3, waveTop + waveH / 2 - 8, 1.4, 16);
      ctx.fillRect(hx + 5.6, waveTop + waveH / 2 - 8, 1.4, 16);
    };
    drawHandle(sx, true);
    drawHandle(ex, false);

    // Live playhead cursor during preview playback
    if (state.trimPlaying && state.audioCtx) {
      const elapsed = state.audioCtx.currentTime - state.trimPlayStartedAt;
      const curT = state.trimPlayOffset + elapsed;
      if (curT >= state.trimStart && curT <= state.trimEnd) {
        const px = xOf(curT);
        ctx.fillStyle = "#ffffff";
        ctx.fillRect(px - 1, waveTop - 2, 2, waveH + 6);
      }
    }
  }

  function wireTrimCanvasInteractions() {
    const canvas = $("cloneTrimCanvas");
    if (!canvas) return;
    const getRel = (ev) => {
      const rect = canvas.getBoundingClientRect();
      const x = Math.max(0, Math.min(rect.width, ev.clientX - rect.left));
      return { x, w: Math.max(1, rect.width), t: (x / Math.max(1, rect.width)) * state.cloneDuration };
    };

    canvas.addEventListener("pointerdown", (ev) => {
      if (!state.cloneDuration) return;
      stopTrimPreview();
      const { x, w, t } = getRel(ev);
      const sx = (state.trimStart / state.cloneDuration) * w;
      const ex = (state.trimEnd / state.cloneDuration) * w;
      state.trimDragOriginX = x;
      state.trimDragOrigStart = state.trimStart;
      state.trimDragOrigEnd = state.trimEnd;

      if (Math.abs(x - sx) <= 13) state.trimDragMode = "left";
      else if (Math.abs(x - ex) <= 13) state.trimDragMode = "right";
      else if (x > sx && x < ex) state.trimDragMode = "move";
      else {
        state.trimDragMode = "new";
        state.trimStart = t;
        state.trimEnd = Math.min(state.cloneDuration, t + 0.1);
      }
      canvas.setPointerCapture(ev.pointerId);
      drawTrimCanvas();
      updateTrimReadout();
    });

    canvas.addEventListener("pointermove", (ev) => {
      if (!state.cloneDuration) return;
      const { x, w, t } = getRel(ev);
      if (!state.trimDragMode) {
        const sx = (state.trimStart / state.cloneDuration) * w;
        const ex = (state.trimEnd / state.cloneDuration) * w;
        if (Math.abs(x - sx) <= 13 || Math.abs(x - ex) <= 13) canvas.style.cursor = "ew-resize";
        else if (x > sx && x < ex) canvas.style.cursor = "grab";
        else canvas.style.cursor = "crosshair";
        return;
      }
      const minDur = Math.min(1.0, state.cloneDuration);
      if (state.trimDragMode === "left") {
        state.trimStart = Math.max(0, Math.min(state.trimEnd - minDur, t));
      } else if (state.trimDragMode === "right") {
        state.trimEnd = Math.min(state.cloneDuration, Math.max(state.trimStart + minDur, t));
      } else if (state.trimDragMode === "move") {
        const deltaT = ((x - state.trimDragOriginX) / w) * state.cloneDuration;
        const winDur = state.trimDragOrigEnd - state.trimDragOrigStart;
        const ns = Math.max(0, Math.min(state.cloneDuration - winDur, state.trimDragOrigStart + deltaT));
        state.trimStart = ns;
        state.trimEnd = ns + winDur;
      } else if (state.trimDragMode === "new") {
        const anchor = (state.trimDragOriginX / w) * state.cloneDuration;
        const a = Math.max(0, Math.min(anchor, t));
        const b = Math.min(state.cloneDuration, Math.max(anchor, t));
        state.trimStart = a;
        state.trimEnd = Math.max(b, Math.min(state.cloneDuration, a + minDur));
      }
      drawTrimCanvas();
      updateTrimReadout();
    });

    const endDrag = () => {
      state.trimDragMode = null;
    };
    canvas.addEventListener("pointerup", endDrag);
    canvas.addEventListener("pointercancel", endDrag);
  }

  function applyDecodedCloneBuffer(buf, fileName) {
    state.cloneAudioBuffer = buf;
    state.cloneDuration = buf.duration;
    const ch0 = buf.getChannelData(0);
    state.cloneTrimPeaks = computeTrimPeaks(ch0, 260);
    const best = suggestBestCloneSegment(ch0, buf.sampleRate);
    state.recommendedStart = best.start;
    state.recommendedEnd = best.end;
    state.trimStart = best.start;
    state.trimEnd = best.end;
    $("cloneRefFileName").textContent = fileName;
    $("cloneDropTitle").textContent = `Đã chọn: ${fileName} (${formatSecLabel(buf.duration)})`;
    $("cloneTrimWrap").style.display = "block";
    updateTrimReadout();
    requestAnimationFrame(drawTrimCanvas);
  }

  async function setCloneRefFile(blob, name) {
    stopTrimPreview();
    state.cloneRefBlob = blob;
    state.cloneRefName = name || "mau_giong.wav";
    $("cloneRefFileName").textContent = state.cloneRefName;
    $("cloneDropTitle").textContent = `Đang phân tích sóng âm: ${state.cloneRefName}…`;

    const ctx = ensureAudioCtx();
    let decoded = null;
    if (ctx) {
      try {
        const ab = await blob.arrayBuffer();
        decoded = await ctx.decodeAudioData(ab.slice(0));
      } catch {}
      // Fallback: let the Rust backend decode FLAC/M4A/OGG/WebM into preview WAV
      if (!decoded) {
        try {
          const fd = new FormData();
          fd.append("audio", blob, state.cloneRefName);
          const resp = await apiFetch("/api/clone/decode-preview", { method: "POST", body: fd });
          const wavBlob = await resp.blob();
          const ab2 = await wavBlob.arrayBuffer();
          decoded = await ctx.decodeAudioData(ab2.slice(0));
        } catch (err) {
          showToast("Không vẽ được sóng âm xem trước — tệp gốc vẫn sẽ được gửi khi nhân bản.", "info");
        }
      }
    }
    if (decoded) {
      applyDecodedCloneBuffer(decoded, state.cloneRefName);
      if (decoded.duration > 8.5) {
        showToast(
          `Đã tự gợi ý đoạn sạch nhất ${formatSecLabel(state.trimStart)} → ${formatSecLabel(state.trimEnd)}. Bạn có thể kéo thả để chỉnh lại.`,
          "info"
        );
      }
    } else {
      $("cloneDropTitle").textContent = `Đã chọn: ${state.cloneRefName}`;
      $("cloneTrimWrap").style.display = "none";
      state.cloneAudioBuffer = null;
      state.cloneDuration = 0;
    }
  }

  function getTrimmedCloneWavBlob() {
    if (!state.cloneAudioBuffer || state.cloneDuration <= 0) {
      return state.cloneRefBlob;
    }
    const buf = state.cloneAudioBuffer;
    const sr = buf.sampleRate;
    const sIdx = Math.max(0, Math.floor(state.trimStart * sr));
    const eIdx = Math.min(buf.length, Math.ceil(state.trimEnd * sr));
    const n = Math.max(1, eIdx - sIdx);
    const mono = new Float32Array(n);
    const chCount = buf.numberOfChannels || 1;
    for (let c = 0; c < chCount; c++) {
      const data = buf.getChannelData(c);
      for (let i = 0; i < n; i++) mono[i] += data[sIdx + i] / chCount;
    }
    return encodeFloatToWav16(mono, sr, 15);
  }

  function synthesizeSyntheticSpeechBuffer(ctx, durSec = 12.0) {
    const sr = ctx.sampleRate || 24000;
    const n = Math.floor(sr * durSec);
    const buf = ctx.createBuffer(1, n, sr);
    const d = buf.getChannelData(0);
    // Natural-looking demo syllables separated by quiet gaps for trimmer preview fallback
    const segs = [
      [0.8, 2.3, 0.32],
      [2.6, 5.4, 0.85],
      [5.7, 8.8, 0.92],
      [9.3, 11.1, 0.45],
    ];
    for (let i = 0; i < n; i++) {
      const t = i / sr;
      let env = 0.012;
      for (const [a, b, amp] of segs) {
        if (t >= a && t <= b) {
          const syll = 0.55 + 0.45 * Math.sin((t - a) * 18.0) * Math.sin((t - a) * 4.5);
          env = amp * syll;
          break;
        }
      }
      d[i] = env * (0.55 * Math.sin(2 * Math.PI * 195 * t) + 0.25 * Math.sin(2 * Math.PI * 390 * t));
    }
    return buf;
  }

  async function toggleMicRecord() {
    const card = $("micStudioCard");
    if (state.recording) {
      state.recording = false;
      clearInterval(state.recTimerId);
      cancelAnimationFrame(state.recMeterRaf);
      card.classList.remove("recording");
      $("recordMicBtn").className = "btn btn-primary";
      $("recordBtnIcon").innerHTML = icon("mic", "icon-sm");
      $("recordBtnLabel").textContent = "Thu lại";

      let wavBlob = null;
      if (state.recMode === "mediarecorder" && state.recMediaRecorder) {
        const mr = state.recMediaRecorder;
        wavBlob = await new Promise((resolve) => {
          mr.onstop = () => {
            resolve(new Blob(state.recMediaParts, { type: mr.mimeType || "audio/webm" }));
          };
          mr.stop();
        });
        if (state.recStream) state.recStream.getTracks().forEach((t) => t.stop());
      } else {
        const sr = state.recCtx ? state.recCtx.sampleRate : 48000;
        if (state.recNode) state.recNode.disconnect();
        if (state.recStream) state.recStream.getTracks().forEach((t) => t.stop());
        if (state.recCtx) await state.recCtx.close().catch(() => {});
        wavBlob = encodeMonoWav16(state.recChunks, sr);
      }
      state.recCtx = null;
      state.recStream = null;
      state.recNode = null;
      state.recMediaRecorder = null;

      await setCloneRefFile(wavBlob, `thu_micro_${Date.now()}.wav`);
      showToast("Đã thu xong! Kéo hai thanh cam nếu muốn cắt gọn hơn.", "success");
      return;
    }

    try {
      if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
        throw new Error("NO_MIC_API");
      }
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      const Ctx = window.AudioContext || window.webkitAudioContext;
      const ctx = new Ctx();
      if (ctx.state === "suspended") await ctx.resume();
      const src = ctx.createMediaStreamSource(stream);
      const analyser = ctx.createAnalyser();
      analyser.fftSize = 128;

      if (typeof ctx.createScriptProcessor === "function") {
        state.recMode = "webaudio";
        const proc = ctx.createScriptProcessor(4096, 1, 1);
        state.recChunks = [];
        proc.onaudioprocess = (ev) => {
          if (!state.recording) return;
          state.recChunks.push(new Float32Array(ev.inputBuffer.getChannelData(0)));
        };
        src.connect(analyser);
        analyser.connect(proc);
        proc.connect(ctx.destination);
        state.recNode = proc;
      } else {
        state.recMode = "mediarecorder";
        state.recMediaParts = [];
        src.connect(analyser);
        const mr = new MediaRecorder(stream);
        mr.ondataavailable = (ev) => {
          if (ev.data && ev.data.size > 0) state.recMediaParts.push(ev.data);
        };
        mr.start();
        state.recMediaRecorder = mr;
      }

      state.recCtx = ctx;
      state.recStream = stream;
      state.recAnalyser = analyser;
      state.recording = true;
      state.recStartTime = Date.now();
      card.classList.add("recording");
      $("recordMicBtn").className = "btn btn-record-active";
      $("recordBtnIcon").innerHTML = icon("stop", "icon-sm");
      $("recordBtnLabel").textContent = "Dừng thu";
      state.recTimerId = setInterval(() => {
        $("recordTimer").textContent = formatTenths((Date.now() - state.recStartTime) / 1000);
      }, 100);

      const meter = $("micMeterCanvas");
      const mctx = meter.getContext("2d");
      const bins = new Uint8Array(analyser.frequencyBinCount);
      const drawMeter = () => {
        if (!state.recording) {
          mctx.clearRect(0, 0, meter.width, meter.height);
          return;
        }
        analyser.getByteFrequencyData(bins);
        mctx.clearRect(0, 0, meter.width, meter.height);
        const bars = 32;
        const bw = (meter.width - (bars - 1) * 3) / bars;
        for (let i = 0; i < bars; i++) {
          const val = (bins[i] || 0) / 255;
          const bh = Math.max(3, val * (meter.height - 6));
          mctx.fillStyle = val > 0.72 ? "#e05252" : "#e59a3c";
          mctx.fillRect(i * (bw + 3), (meter.height - bh) / 2, bw, bh);
        }
        state.recMeterRaf = requestAnimationFrame(drawMeter);
      };
      drawMeter();
    } catch {
      if (window.__VIENEU_PREVIEW_ADAPTER__) {
        // Offline preview sandbox cannot access host mic; load synthetic demo wave so user can try the drag-handle trimmer!
        const ctx = ensureAudioCtx();
        if (ctx) {
          const demoBuf = synthesizeSyntheticSpeechBuffer(ctx, 12.0);
          state.cloneRefBlob = encodeFloatToWav16(demoBuf.getChannelData(0), demoBuf.sampleRate, 10);
          state.cloneRefName = "ban_thu_mau.wav";
          $("recordTimer").textContent = "00:12.0";
          applyDecodedCloneBuffer(demoBuf, state.cloneRefName);
          showToast(
            "Bản xem trước không bật được micro — đã nạp sóng âm mẫu 12s để bạn kéo thử!",
            "info"
          );
          return;
        }
      }
      showToast("Chưa có quyền truy cập Micro.", "error", {
        label: "Xem cách bật quyền",
        onClick: () => {
          openModal("settingsModal");
          $("macGuideBody").classList.add("open");
          $("macGuideToggleBtn").setAttribute("aria-expanded", "true");
        },
      });
    }
  }

  // =========================================================================
  // Models, External HF Hub & Local .gguf Import + SSE Progress
  // =========================================================================

  function renderModels(list) {
    const grid = $("modelCatalogGrid");
    grid.innerHTML = list
      .map((m) => {
        const badgeCls = m.recommended ? "badge badge-accent" : m.active ? "badge badge-jade" : "badge";
        const stateBadge = m.active
          ? `<span class="badge badge-jade">Đang dùng</span>`
          : m.ready
          ? `<span class="badge">Đã tải</span>`
          : "";
        const sizeLabel = m.disk_bytes > 0 ? formatBytes(m.disk_bytes) : m.approx_size || "";
        return `<div class="model-card${m.active ? " active-model" : ""}">
          <div>
            <div style="display:flex; justify-content:space-between; gap:8px; margin-bottom:6px; align-items:flex-start;">
              <div>
                <div class="model-title">${esc(m.title)}</div>
                <p class="model-sub">${esc(m.subtitle)}</p>
              </div>
              ${stateBadge}
            </div>
            <div style="display:flex; gap:6px; flex-wrap:wrap; margin-top:10px;">
              <span class="${badgeCls}">${esc(m.badge)}</span>
              ${sizeLabel ? `<span class="badge badge-mono">${esc(sizeLabel)}</span>` : ""}
            </div>
          </div>
          <div class="model-actions">
            ${
              m.ready
                ? `${
                    !m.active && m.id !== "clone_assets" && m.id !== "cuda_runtime"
                      ? `<button type="button" class="btn btn-primary btn-sm" data-activate-model="${esc(m.id)}">Dùng bản này</button>`
                      : `<span class="badge badge-jade">${m.active ? "Đang dùng" : "Sẵn sàng"}</span>`
                  }
                   <button type="button" class="btn btn-secondary btn-sm" data-delete-model="${esc(m.id)}" data-model-title="${esc(m.title)}">
                     ${icon("trash", "icon-sm")}<span>Xoá</span>
                   </button>`
                : `<button type="button" class="btn btn-primary btn-sm" data-download-model="${esc(m.id)}" data-model-title="${esc(m.title)}" data-gated-url="${esc(m.gated_url || "")}" ${m.requires_token ? 'data-needs-token="1"' : ""}>
                     ${icon("download", "icon-sm")}<span>${m.requires_token ? "Nhập mã & tải" : "Tải về"}</span>
                   </button>`
            }
          </div>
        </div>`;
      })
      .join("");
  }

  function formatDownloadShortName(target) {
    const raw = String(target || "");
    if (raw.startsWith("custom:")) {
      return `HuggingFace · ${raw.slice("custom:".length).replace(/--/g, "/")}`;
    }
    switch (raw) {
      case "base":
        return "Bản Chuẩn (v3-Turbo Base)";
      case "q8":
        return "Bản Gọn nhẹ (v3-Turbo Q8)";
      case "nano":
        return "Bản Siêu nhẹ (v3-Nano)";
      case "enhanced":
        return "Bản Nâng cao (Enhanced)";
      case "clone_assets":
        return "ONNX Runtime & Nhân bản giọng";
      case "cuda_runtime":
        return "Bộ tăng tốc GPU NVIDIA CUDA";
      case "app_update":
        return "Cập nhật VieNeu TTS Rust";
      default:
        return "Gói dữ liệu VieNeu";
    }
  }

  function setDlPopoverOpen(open) {
    state.dlPopoverOpen = !!open;
    const pop = $("topbarDlPopover");
    const btn = $("topbarDlBtn");
    if (pop) pop.classList.toggle("open", state.dlPopoverOpen);
    if (btn) btn.setAttribute("aria-expanded", state.dlPopoverOpen ? "true" : "false");
    if (state.dlPopoverOpen && state.hwPopoverOpen) setHwPopoverOpen(false);
  }

  function updateTopbarDownload(snap, pct, speed) {
    const wrap = $("topbarDlWrap");
    const btn = $("topbarDlBtn");
    const pop = $("topbarDlPopover");
    if (!wrap || !btn) return;
    if (state.topbarDlHideTimer) {
      clearTimeout(state.topbarDlHideTimer);
      state.topbarDlHideTimer = null;
    }
    if (!snap || snap.state === "idle") {
      setDlPopoverOpen(false);
      wrap.style.display = "none";
      btn.classList.remove("is-running", "is-done", "is-error");
      return;
    }

    const running = snap.state === "running";
    const done = snap.state === "completed";
    const failed = snap.state === "failed";
    state.topbarDlTarget = snap.target || null;

    if (wrap.style.display !== "inline-flex") {
      wrap.style.display = "inline-flex";
    }
    btn.classList.toggle("is-running", running);
    btn.classList.toggle("is-done", done);
    btn.classList.toggle("is-error", failed);
    if (pop) {
      pop.classList.toggle("is-running", running);
      pop.classList.toggle("is-done", done);
      pop.classList.toggle("is-error", failed);
    }

    const shortName = formatDownloadShortName(snap.target);
    const barPct = done ? 100 : Math.max(6, Math.min(100, pct));
    const iconEl = $("topbarDlIcon");
    const desiredIcon = done ? "check" : failed ? "alert" : "download";
    if (iconEl && iconEl.dataset.dlIconKind !== desiredIcon) {
      iconEl.dataset.dlIconKind = desiredIcon;
      iconEl.innerHTML = icon(desiredIcon, "icon-sm");
    }
    $("topbarDlFill").style.width = `${barPct}%`;
    btn.title = running
      ? `${shortName} (${pct}%) — bấm xem chi tiết`
      : `${shortName} — ${done ? "Tải xong" : "Tải lỗi"}`;

    // Populate summary popover
    if ($("dlPopTitle")) {
      $("dlPopTitle").textContent = done ? "Tải hoàn tất" : failed ? "Tải thất bại" : "Đang tải xuống";
    }
    if ($("dlPopPct")) {
      $("dlPopPct").textContent = failed ? "Lỗi" : `${done ? 100 : pct}%`;
    }
    if ($("dlPopTarget")) {
      $("dlPopTarget").textContent = snap.repo ? `${shortName} · ${snap.repo}` : shortName;
    }
    if ($("dlPopFill")) {
      $("dlPopFill").style.width = `${barPct}%`;
    }
    if ($("dlPopFile")) {
      const idxTxt = snap.file_total > 0 ? ` (${snap.file_index}/${snap.file_total})` : "";
      $("dlPopFile").textContent = snap.file ? `${snap.file}${idxTxt}` : (done ? "Tất cả tệp đã sẵn sàng" : "Đang kết nối…");
    }
    if ($("dlPopSize")) {
      const sizeTxt = snap.total_bytes
        ? `${formatBytes(snap.downloaded_bytes)} / ${formatBytes(snap.total_bytes)}`
        : snap.downloaded_bytes > 0
          ? formatBytes(snap.downloaded_bytes)
          : "";
      const spdTxt = running && speed && speed !== "—" ? speed : "";
      $("dlPopSize").textContent = [sizeTxt, spdTxt].filter(Boolean).join(" · ") || "—";
    }
    if ($("dlPopMsg")) {
      $("dlPopMsg").textContent = snap.error || snap.message || "";
    }
    if ($("dlPopOpenTabBtn")) {
      $("dlPopOpenTabBtn").textContent = snap.target === "app_update" ? "Mở cửa sổ cập nhật" : "Mở mục Bộ giọng AI";
    }

    if (done || failed) {
      state.topbarDlHideTimer = setTimeout(() => {
        if (state.dlPopoverOpen) return;
        wrap.style.display = "none";
        btn.classList.remove("is-running", "is-done", "is-error");
      }, done ? 5000 : 7000);
    }
  }

  function renderDownloadProgress(snap) {
    const running = snap.state === "running";
    const pct = snap.percent != null ? Math.round(snap.percent) : running ? 12 : 100;
    const speed = snap.speed_bps > 0 ? `${(snap.speed_bps / (1024 * 1024)).toFixed(1)} MB/s` : "—";

    updateTopbarDownload(snap, pct, speed);

    if (snap.target === "app_update") {
      $("updProgressWrap").style.display = "block";
      $("updProgressMsg").textContent = snap.message || "Đang tải…";
      $("updProgressPct").textContent = `${pct}%`;
      $("updProgressFill").classList.toggle("running", running);
      $("updProgressFill").style.width = `${Math.max(4, Math.min(100, pct))}%`;
      if (snap.state === "completed") {
        $("updInstallBtn").disabled = false;
        $("updInstallLabel").textContent = "Đã tải xong";
      }
      return;
    }

    $("downloadConsole").style.display = "block";
    $("dlConsoleTitle").textContent = running
      ? "Đang tải về…"
      : snap.state === "completed"
      ? "Tải xong!"
      : "Tải chưa thành công";
    $("dlConsoleMessage").textContent = snap.message || "";
    $("dlPercentBadge").textContent = `${pct}%`;
    $("dlSpeedBadge").textContent = speed;
    $("dlFileBadge").textContent = snap.file_total ? `${snap.file_index}/${snap.file_total}` : "—";
    $("dlProgressFill").classList.toggle("running", running);
    $("dlProgressFill").style.width = `${Math.max(4, Math.min(100, pct))}%`;
    $("dlLogBox").innerHTML = (snap.logs || []).map((l) => `<div>${esc(l)}</div>`).join("");
    $("dlLogBox").scrollTop = $("dlLogBox").scrollHeight;

    // Mirror on onboarding banner
    $("onboardingProgressWrap").style.display = running || snap.state === "completed" ? "block" : "none";
    $("onboardingProgressFill").classList.toggle("running", running);
    $("onboardingProgressFill").style.width = `${Math.max(4, Math.min(100, pct))}%`;
    $("onboardingProgressText").textContent = `${pct}% · ${snap.message || ""}`;
  }

  function ensureDownloadEvents() {
    if (window.__VIENEU_PREVIEW_ADAPTER__) return;
    if (state.dlEvents) return;
    const es = new EventSource(apiUrl("/api/models/download/events"));
    state.dlEvents = es;
    es.onmessage = (ev) => {
      try {
        const snap = JSON.parse(ev.data);
        renderDownloadProgress(snap);
        if (snap.state === "completed" || snap.state === "failed") {
          refreshStatus();
          refreshVoices();
          showToast(
            snap.message || "Đã cập nhật trạng thái tải.",
            snap.state === "completed" ? "success" : "error"
          );
        }
      } catch {}
    };
  }

  async function startModelDownload(payload) {
    try {
      ensureDownloadEvents();
      await apiFetch("/api/models/download", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      showToast("Đang bắt đầu tải…", "info");
    } catch (e) {
      showToast(e.message, "error");
    }
  }

  // =========================================================================
  // GitHub Releases Auto-Updater & Safe Changelog Markdown Renderer
  // =========================================================================

  function formatInlineMd(raw) {
    let s = esc(raw);
    s = s.replace(/`([^`]+)`/g, "<code>$1</code>");
    s = s.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
    return s;
  }

  function renderChangelogMarkdown(md) {
    const lines = String(md || "").replace(/\r\n/g, "\n").split("\n");
    let html = "";
    let inList = false;
    const closeList = () => {
      if (inList) {
        html += "</ul>";
        inList = false;
      }
    };
    for (const rawLine of lines) {
      const line = rawLine.trim();
      if (!line) {
        closeList();
        continue;
      }
      if (line.startsWith("### ")) {
        closeList();
        html += `<h4>${formatInlineMd(line.slice(4))}</h4>`;
      } else if (line.startsWith("## ") || line.startsWith("# ")) {
        closeList();
        html += `<h3>${formatInlineMd(line.replace(/^#+\s*/, ""))}</h3>`;
      } else if (/^[-*+]\s+/.test(line)) {
        if (!inList) {
          html += "<ul>";
          inList = true;
        }
        html += `<li>${formatInlineMd(line.replace(/^[-*+]\s+/, ""))}</li>`;
      } else {
        closeList();
        html += `<p style="margin:4px 0;">${formatInlineMd(line)}</p>`;
      }
    }
    closeList();
    return html || "<p>Chưa có ghi chú cập nhật chi tiết.</p>";
  }

  function renderUpdateModal(info) {
    state.updateInfo = info;
    const pill = $("versionUpdateBtn");
    const curVer = info.current_version || "0.2.9";
    const latestVer = info.latest_version || curVer;
    $("updCurrentVer").textContent = `v${curVer}`;
    $("updLatestVer").textContent = `v${latestVer}`;
    $("updOpenGithubBtn").href = info.html_url || "https://github.com/vuisme/VieNeu-TTS-Rust/releases";

    const badge = $("updStatusBadge");
    if (info.has_update) {
      pill.classList.add("has-update");
      $("versionPillText").textContent = `v${curVer} · Có bản mới`;
      badge.className = "badge badge-accent";
      badge.textContent = "Có bản mới";
    } else {
      pill.classList.remove("has-update");
      $("versionPillText").textContent = `v${curVer}`;
      badge.className = "badge badge-jade";
      badge.textContent = "Đã mới nhất";
    }

    const asset = info.asset;
    if (asset) {
      $("updAssetBadge").style.display = "inline-flex";
      $("updAssetBadge").textContent = `${asset.name}${asset.size ? ` · ${formatBytes(asset.size)}` : ""}`;
      $("updInstallBtn").disabled = !info.has_update;
      $("updInstallLabel").textContent = info.has_update
        ? `Cập nhật lên v${latestVer}`
        : `Đã ở bản v${curVer}`;
    } else {
      $("updAssetBadge").style.display = "none";
      $("updInstallBtn").disabled = true;
      $("updInstallLabel").textContent = info.has_update ? "Mở GitHub để tải" : "Đã mới nhất";
    }

    const releases = info.recent_releases && info.recent_releases.length
      ? info.recent_releases
      : [{ tag: info.latest_tag, version: latestVer, published_at: info.published_at, body: info.changelog_markdown }];
    const tabsEl = $("updReleaseTabs");
    tabsEl.innerHTML = releases
      .map((r, i) => {
        const dt = r.published_at ? new Date(r.published_at).toLocaleDateString("vi-VN") : "";
        return `<button type="button" class="chip${i === state.activeReleaseIdx ? " active" : ""}" data-rel-idx="${i}">
          v${esc(r.version)}${dt ? ` · ${esc(dt)}` : ""}
        </button>`;
      })
      .join("");
    const activeRel = releases[state.activeReleaseIdx] || releases[0];
    $("updChangelogBody").innerHTML = renderChangelogMarkdown(activeRel.body);
  }

  async function checkForUpdates(silent = true) {
    try {
      if (!silent) {
        $("updStatusBadge").className = "badge";
        $("updStatusBadge").textContent = "Đang kiểm tra…";
      }
      const resp = await apiFetch("/api/update/check");
      const info = await resp.json();
      state.activeReleaseIdx = 0;
      renderUpdateModal(info);
      if (!silent) {
        showToast(
          info.has_update
            ? `Phát hiện bản mới v${info.latest_version}!`
            : `Bạn đang dùng bản mới nhất (v${info.current_version}).`,
          info.has_update ? "info" : "success"
        );
      } else if (info.has_update) {
        showToast(`Có bản cập nhật mới VieNeu TTS Rust v${info.latest_version}`, "info", {
          label: "Xem Changelog",
          onClick: () => openModal("updateModal"),
        });
      }
    } catch (e) {
      if (!silent) {
        $("updStatusBadge").className = "badge badge-danger";
        $("updStatusBadge").textContent = "Không kiểm tra được";
        $("updChangelogBody").textContent = e.message;
        showToast(e.message, "error");
      }
    }
  }

  // Event wiring
  function wireEvents() {
    document.querySelectorAll(".nav-tab").forEach((b) =>
      b.addEventListener("click", () => switchTab(b.dataset.tab))
    );
    window.addEventListener("resize", () => {
      moveTabIndicator();
      drawTrimCanvas();
    });

    $("themeToggleBtn").addEventListener("click", () => {
      const next = state.theme === "dark" ? "light" : "dark";
      applyTheme(next);
      saveUiPrefs({ theme: next }, true);
    });
    $("settingsBtn").addEventListener("click", () => openModal("settingsModal"));
    $("engineStatusBtn").addEventListener("click", () => openModal("settingsModal"));

    $("topbarDlBtn").addEventListener("click", (e) => {
      e.stopPropagation();
      setDlPopoverOpen(!state.dlPopoverOpen);
    });
    if ($("dlPopOpenTabBtn")) {
      $("dlPopOpenTabBtn").addEventListener("click", () => {
        setDlPopoverOpen(false);
        if (state.topbarDlTarget === "app_update") {
          openModal("updateModal");
        } else {
          switchTab("models");
          const box = $("downloadConsole");
          if (box && box.style.display !== "none") {
            box.scrollIntoView({ behavior: "smooth", block: "nearest" });
          }
        }
      });
    }

    // Topbar hardware telemetry popover
    if ($("hwMonitorBtn")) {
      $("hwMonitorBtn").addEventListener("click", (e) => {
        e.stopPropagation();
        if (state.dlPopoverOpen) setDlPopoverOpen(false);
        setHwPopoverOpen(!state.hwPopoverOpen);
      });
    }
    if ($("hwReleaseBtn")) {
      $("hwReleaseBtn").addEventListener("click", async () => {
        try {
          await apiFetch("/api/memory/release", { method: "POST" });
          await refreshStatus();
          await refreshTelemetry(true);
          showToast("Đã giải phóng RAM & GPU.", "success");
        } catch (e) {
          showToast(e.message, "error");
        }
      });
    }
    document.addEventListener("click", (e) => {
      if (state.hwPopoverOpen && !e.target.closest("#hwMonitorWrap")) {
        setHwPopoverOpen(false);
      }
      if (state.dlPopoverOpen && !e.target.closest("#topbarDlWrap")) {
        setDlPopoverOpen(false);
      }
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        if (state.hwPopoverOpen) setHwPopoverOpen(false);
        if (state.dlPopoverOpen) setDlPopoverOpen(false);
      }
    });

    // Frameless topbar drag + double-click maximize + custom window controls
    const headerEl = $("studioHeader");
    if (headerEl) {
      headerEl.addEventListener("mousedown", (e) => {
        if (e.button !== 0) return;
        if (e.target.closest("button, a, input, select, textarea, label, [role='button'], .hw-popover, .dl-popover")) return;
        if (!window.__VIENEU_WINDOW_CHROME__) return;
        if (e.detail === 2) {
          postWindowCmd("win:toggle_maximize");
          return;
        }
        postWindowCmd("win:drag");
      });
    }
    if ($("winMinBtn")) {
      $("winMinBtn").addEventListener("click", () => {
        if (!postWindowCmd("win:minimize") && window.__VIENEU_PREVIEW_ADAPTER__) {
          showToast("Thu nhỏ cửa sổ (hoạt động trên bản Desktop cài đặt).", "info");
        }
      });
    }
    if ($("winMaxBtn")) {
      $("winMaxBtn").addEventListener("click", () => {
        if (!postWindowCmd("win:toggle_maximize")) {
          setWindowMaximizedUI(!state.windowMaximized);
        }
      });
    }
    if ($("winCloseBtn")) {
      $("winCloseBtn").addEventListener("click", () => {
        if (!postWindowCmd("win:close") && window.__VIENEU_PREVIEW_ADAPTER__) {
          showToast("Đóng cửa sổ (hoạt động trên bản Desktop cài đặt).", "info");
        }
      });
    }

    $("versionUpdateBtn").addEventListener("click", () => {
      openModal("updateModal");
      if (!state.updateInfo) checkForUpdates(false);
    });
    $("settingsCheckUpdateBtn").addEventListener("click", () => {
      closeModal("settingsModal");
      openModal("updateModal");
      checkForUpdates(false);
    });
    $("updRecheckBtn").addEventListener("click", () => checkForUpdates(false));
    $("updReleaseTabs").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-rel-idx]");
      if (!btn || !state.updateInfo) return;
      state.activeReleaseIdx = Number(btn.dataset.relIdx || 0);
      renderUpdateModal(state.updateInfo);
    });
    $("updInstallBtn").addEventListener("click", async () => {
      const asset = state.updateInfo?.asset;
      if (!asset) return;
      ensureDownloadEvents();
      $("updInstallBtn").disabled = true;
      $("updInstallLabel").textContent = "Đang tải…";
      $("updProgressWrap").style.display = "block";
      try {
        await apiFetch("/api/update/install", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            download_url: asset.download_url,
            asset_name: asset.name,
            checksum_url: state.updateInfo?.checksum_url || null,
            launch: true,
          }),
        });
        showToast(`Đang tải ${asset.name} từ GitHub Releases…`, "info");
      } catch (e) {
        $("updInstallBtn").disabled = false;
        $("updInstallLabel").textContent = "Thử lại";
        showToast(e.message, "error");
      }
    });

    document.querySelectorAll("[data-close-modal]").forEach((btn) =>
      btn.addEventListener("click", () => closeModal(btn.dataset.closeModal))
    );
    document.querySelectorAll(".modal-backdrop").forEach((m) =>
      m.addEventListener("click", (e) => {
        if (e.target === m) m.classList.remove("open");
      })
    );
    $("confirmModalOkBtn").addEventListener("click", () => {
      const fn = state.confirmCallback;
      state.confirmCallback = null;
      closeModal("confirmModal");
      if (fn) fn();
    });

    // HF Token Modal confirm (Enhanced / gated repos)
    $("hfModalConfirmBtn").addEventListener("click", () => {
      const tok = $("hfModalTokenInput").value.trim();
      if (!tok) return showToast("Vui lòng dán HuggingFace Read Token (bắt đầu bằng hf_).", "error");
      const model = state.pendingTokenModel || "enhanced";
      $("hfTokenInput").value = tok;
      closeModal("hfTokenModal");
      startModelDownload({ model, hf_token: tok });
    });

    // Settings controls
    $("settingAutoRelease").addEventListener("change", (e) =>
      updateSettings({ auto_release_ram: e.target.checked })
    );
    $("settingUseGpu").addEventListener("change", (e) => {
      const rt = state.status?.runtime || {};
      if (e.target.checked && rt.can_download_cuda_runtime && !rt.cuda_runtime_ready) {
        e.target.checked = false;
        closeModal("settingsModal");
        switchTab("models");
        startModelDownload({ model: "cuda_runtime", activate_gpu: true });
        showToast("Đang tải Bộ tăng tốc GPU NVIDIA CUDA — sẽ tự bật GPU ngay khi hoàn tất…", "info");
        return;
      }
      updateSettings({ device: e.target.checked ? "gpu" : "cpu" });
    });
    $("openDownloadsBtn").addEventListener("click", openDownloadsFolder);
    $("releaseMemoryNowBtn").addEventListener("click", async () => {
      try {
        await apiFetch("/api/memory/release", { method: "POST" });
        await refreshStatus();
        await refreshTelemetry(true);
        showToast("Đã giải phóng RAM & GPU.", "success");
      } catch (e) {
        showToast(e.message, "error");
      }
    });

    // Templates (sample text only)
    $("promptTemplates").innerHTML =
      `<span class="template-strip-label">Văn bản mẫu</span>` +
      PROMPT_TEMPLATES.map(
        (t, i) => `<button type="button" class="chip" data-tpl="${i}">${esc(t.label)}</button>`
      ).join("");
    $("promptTemplates").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-tpl]");
      if (!btn) return;
      $("ttsTextInput").value = PROMPT_TEMPLATES[Number(btn.dataset.tpl)].text;
      updateComposerStats();
    });

    // Official inline emotion & pause tags inserted at cursor
    const insertTagAtCursor = (el, tag) => {
      if (!el) return;
      const val = el.value || "";
      const start = typeof el.selectionStart === "number" ? el.selectionStart : val.length;
      const end = typeof el.selectionEnd === "number" ? el.selectionEnd : val.length;
      const scrollTop = el.scrollTop;
      const before = val.slice(0, start);
      const after = val.slice(end);
      const needLeadingSpace = before.length > 0 && !/[\s(\[{“"']$/.test(before);
      const needTrailingSpace = after.length === 0 || !/^[\s,.;:!?)\]}”"']/.test(after);
      const chunk = `${needLeadingSpace ? " " : ""}${tag}${needTrailingSpace ? " " : ""}`;
      el.value = before + chunk + after;
      const caret = before.length + chunk.length;
      el.focus();
      el.setSelectionRange(caret, caret);
      el.scrollTop = scrollTop;
      updateComposerStats();
    };
    if ($("inlineTagChips")) {
      $("inlineTagChips").innerHTML = INLINE_TAGS.map((item) =>
        item.sep
          ? `<span class="tag-insert-sep" aria-hidden="true"></span>`
          : `<button type="button" class="tag-insert-chip kind-${item.kind}" data-insert-tag="${esc(item.tag)}" title="${esc(item.tip)}">${esc(item.tag)}</button>`
      ).join("");
      $("inlineTagChips").addEventListener("click", (e) => {
        const btn = e.target.closest("[data-insert-tag]");
        if (!btn) return;
        insertTagAtCursor($("ttsTextInput"), btn.dataset.insertTag);
      });
    }

    // Emotion chips
    $("emotionChips").innerHTML = EMOTIONS.map(
      (em) =>
        `<button type="button" class="chip${em.id === state.emotion ? " active" : ""}" data-emotion="${em.id}">${esc(em.label)}</button>`
    ).join("");
    $("emotionChips").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-emotion]");
      if (!btn) return;
      state.emotion = btn.dataset.emotion;
      const found = EMOTIONS.find((x) => x.id === state.emotion);
      $("emotionActiveLabel").textContent = found ? found.label : state.emotion;
      $("emotionChips").querySelectorAll(".chip").forEach((c) =>
        c.classList.toggle("active", c.dataset.emotion === state.emotion)
      );
      saveUiPrefs({ emotion: state.emotion }, true);
    });

    // Composer controls
    $("ttsTextInput").addEventListener("input", updateComposerStats);
    $("ttsTextInput").addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key === "Enter") synthesizeMain();
    });
    $("clearTextBtn").addEventListener("click", () => {
      $("ttsTextInput").value = "";
      updateComposerStats();
    });
    $("importTextFile").addEventListener("change", async (e) => {
      const file = e.target.files?.[0];
      if (!file) return;
      $("ttsTextInput").value = await file.text();
      updateComposerStats();
      e.target.value = "";
    });
    $("synthesizeBtn").addEventListener("click", synthesizeMain);
    $("cancelSynthBtn").addEventListener("click", cancelActiveSynth);
    $("inspectG2pBtn").addEventListener("click", inspectG2p);
    $("closeG2pBtn").addEventListener("click", () => ($("g2pPanel").style.display = "none"));
    $("clearHistoryBtn").addEventListener("click", () => {
      state.history = [];
      renderHistory();
    });
    $("historyList").addEventListener("click", (e) => {
      const playBtn = e.target.closest("[data-play-take]");
      if (playBtn) {
        const t = state.history.find((x) => x.id === playBtn.dataset.playTake);
        if (t) loadAndPlayTrack({ ...t, url: URL.createObjectURL(t.blob), temporary: true });
      }
      const saveBtn = e.target.closest("[data-save-take]");
      if (saveBtn) {
        const t = state.history.find((x) => x.id === saveBtn.dataset.saveTake);
        if (t) saveBlobToDesktop(t.blob, t.fileName);
      }
    });

    $("studioVoiceSelect").addEventListener("change", (e) => {
      state.selectedVoice = e.target.value;
      renderSelectedVoiceCard();
      renderCustomVoices();
      renderPresetVoices();
      saveUiPrefs({ selected_voice: state.selectedVoice }, true);
    });
    $("openVoicesTabBtn").addEventListener("click", () => switchTab("voices"));
    $("previewSelectedVoiceBtn").addEventListener("click", () => {
      const v = findVoiceById(state.selectedVoice);
      previewVoice(state.selectedVoice, v ? v.name : state.selectedVoice);
    });
    $("speedSlider").addEventListener("input", (e) => {
      const v = Number(e.target.value);
      $("speedVal").textContent = `${v.toFixed(2)}×`;
      saveUiPrefs({ speed: v });
    });
    $("formatSelect").addEventListener("change", (e) => {
      saveUiPrefs({ format: e.target.value }, true);
    });
    $("prosodySelect").addEventListener("change", (e) => {
      saveUiPrefs({ prosody: e.target.value }, true);
    });
    $("styleSelect").addEventListener("change", (e) => {
      saveUiPrefs({ style: e.target.value }, true);
    });
    $("emotionStrengthSlider").addEventListener("input", (e) => {
      const v = Number(e.target.value);
      $("emotionStrengthVal").textContent = v.toFixed(1);
      saveUiPrefs({ emotion_strength: v });
    });
    $("tempSlider").addEventListener("input", (e) => {
      const v = Number(e.target.value);
      $("tempVal").textContent = v.toFixed(2);
      saveUiPrefs({ temperature: v });
    });
    $("topPSlider").addEventListener("input", (e) => {
      const v = Number(e.target.value);
      $("topPVal").textContent = v.toFixed(2);
      saveUiPrefs({ top_p: v });
    });
    $("topKInput").addEventListener("change", (e) => {
      const v = parseInt(e.target.value, 10);
      if (Number.isFinite(v)) saveUiPrefs({ top_k: v });
    });
    $("repPenaltyInput").addEventListener("change", (e) => {
      const v = Number(e.target.value);
      if (Number.isFinite(v)) saveUiPrefs({ repetition_penalty: v });
    });
    $("maxCharsInput").addEventListener("change", (e) => {
      const v = parseInt(e.target.value, 10);
      if (Number.isFinite(v)) saveUiPrefs({ max_chars: v });
    });
    $("cloneCandInput").addEventListener("change", (e) => {
      const v = parseInt(e.target.value, 10);
      if (Number.isFinite(v)) saveUiPrefs({ clone_candidates: v });
    });
    $("nanoStepsInput").addEventListener("change", (e) => {
      const v = parseInt(e.target.value, 10);
      if (Number.isFinite(v)) saveUiPrefs({ nano_steps: v });
    });
    $("nanoCfgInput").addEventListener("change", (e) => {
      const v = Number(e.target.value);
      if (Number.isFinite(v)) saveUiPrefs({ nano_cfg: v });
    });
    $("nanoSwayInput").addEventListener("change", (e) => {
      const v = Number(e.target.value);
      if (Number.isFinite(v)) saveUiPrefs({ nano_sway: v });
    });
    const wireAccordion = (btnId, bodyId) => {
      const btn = $(btnId);
      const body = $(bodyId);
      if (!btn || !body) return;
      btn.addEventListener("click", () => {
        const open = body.classList.toggle("open");
        btn.setAttribute("aria-expanded", open ? "true" : "false");
      });
    };
    wireAccordion("expExpressToggleBtn", "expExpressBody");
    wireAccordion("advToggleBtn", "advBody");
    wireAccordion("externalHubToggleBtn", "externalHubBody");
    wireAccordion("macGuideToggleBtn", "macGuideBody");
    wireAccordion("creditsToggleBtn", "creditsBody");

    // Open external https:// links cleanly in the OS default browser when inside native WebView
    document.addEventListener("click", (e) => {
      const link = e.target.closest && e.target.closest('a[target="_blank"][href^="https://"]');
      if (!link) return;
      if (window.ipc && typeof window.ipc.postMessage === "function") {
        e.preventDefault();
        try {
          window.ipc.postMessage(`open:${link.href}`);
        } catch {}
      }
    });

    // Onboarding & Models
    $("quickDownloadRecBtn").addEventListener("click", () => {
      const m = $("quickDownloadRecBtn").dataset.recModel || "base";
      startModelDownload({ model: m });
    });
    $("onboardingOpenModelsBtn").addEventListener("click", () => switchTab("models"));
    $("downloadCloneAssetsBtn").addEventListener("click", () => startModelDownload({ model: "clone_assets" }));
    $("refreshModelsBtn").addEventListener("click", refreshStatus);
    $("downloadCustomRepoBtn").addEventListener("click", () => {
      const hf_repo = $("customRepoInput").value.trim();
      if (!hf_repo) return showToast("Nhập mã HuggingFace repo (owner/repo) hoặc URL.", "error");
      startModelDownload({
        hf_repo,
        hf_rev: $("customRevInput").value.trim() || "main",
        hf_token: $("hfTokenInput").value.trim() || null,
      });
    });

    // Local external model import (path or .gguf file upload)
    $("importLocalPathBtn").addEventListener("click", async () => {
      const local_path = $("localModelPathInput").value.trim();
      if (!local_path) return showToast("Nhập đường dẫn tệp .gguf hoặc thư mục model trên máy.", "error");
      try {
        const resp = await apiFetch("/api/models/import-local", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ local_path }),
        });
        const data = await resp.json();
        $("localModelPathInput").value = "";
        showToast(`Đã nhập model ngoài: ${data.id}`, "success");
        refreshStatus();
      } catch (e) {
        showToast(e.message, "error");
      }
    });
    $("importLocalGgufFile").addEventListener("change", async (e) => {
      const file = e.target.files?.[0];
      if (!file) return;
      try {
        showToast(`Đang nhập ${file.name}…`, "info");
        const fd = new FormData();
        fd.append("file", file, file.name);
        const resp = await apiFetch("/api/models/import-local", { method: "POST", body: fd });
        const data = await resp.json();
        showToast(`Đã nhập model ngoài: ${data.id}`, "success");
        refreshStatus();
      } catch (err) {
        showToast(err.message, "error");
      }
      e.target.value = "";
    });

    $("modelCatalogGrid").addEventListener("click", (e) => {
      const dl = e.target.closest("[data-download-model]");
      if (dl) {
        const model = dl.dataset.downloadModel;
        const tok = $("hfTokenInput").value.trim() || $("hfModalTokenInput").value.trim();
        if (dl.dataset.needsToken && !tok) {
          state.pendingTokenModel = model;
          $("hfModalModelTitle").textContent = dl.dataset.modelTitle || "Model Gated HuggingFace";
          if (dl.dataset.gatedUrl) $("hfModalRepoLink").href = dl.dataset.gatedUrl;
          openModal("hfTokenModal");
          $("hfModalTokenInput").focus();
          return;
        }
        startModelDownload({ model, hf_token: tok || null });
      }
      const act = e.target.closest("[data-activate-model]");
      if (act) updateSettings({ active_model: act.dataset.activateModel });
      const del = e.target.closest("[data-delete-model]");
      if (del) {
        const target = del.dataset.deleteModel;
        const title = del.dataset.modelTitle;
        askConfirm(`Xoá ${title}?`, "Tệp model sẽ được gỡ khỏi ổ đĩa để giải phóng dung lượng.", async () => {
          try {
            await apiFetch(`/api/models/storage/${encodeURIComponent(target)}`, { method: "DELETE" });
            showToast(`Đã xoá ${title}.`, "success");
            refreshStatus();
            refreshVoices();
          } catch (err) {
            showToast(err.message, "error");
          }
        });
      }
    });

    // Voices tab
    $("gotoCloneBtn").addEventListener("click", () => switchTab("clone"));
    $("voiceSearchInput").addEventListener("input", (e) => {
      state.filters.search = e.target.value;
      renderPresetVoices();
    });
    $("voiceFilterChips").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-filter-type]");
      if (!btn) return;
      const t = btn.dataset.filterType;
      const v = btn.dataset.filterVal;
      if (t === "region") {
        state.filters.region = v;
        $("voiceFilterChips")
          .querySelectorAll('[data-filter-type="region"]')
          .forEach((c) => c.classList.toggle("active", c.dataset.filterVal === v));
      } else if (t === "gender") {
        state.filters.gender = state.filters.gender === v ? null : v;
        $("voiceFilterChips")
          .querySelectorAll('[data-filter-type="gender"]')
          .forEach((c) => c.classList.toggle("active", c.dataset.filterVal === state.filters.gender));
      } else if (t === "style") {
        state.filters.style = state.filters.style === v ? null : v;
        $("voiceFilterChips")
          .querySelectorAll('[data-filter-type="style"]')
          .forEach((c) => c.classList.toggle("active", c.dataset.filterVal === state.filters.style));
      } else if (t === "featured") {
        state.filters.featured = !state.filters.featured;
        btn.classList.toggle("active", state.filters.featured);
      }
      renderPresetVoices();
    });
    document.addEventListener("click", async (e) => {
      const prev = e.target.closest("[data-preview-voice]");
      if (prev) {
        previewVoice(prev.dataset.previewVoice, prev.dataset.voiceName);
        return;
      }
      const use = e.target.closest("[data-use-voice]");
      if (use) {
        state.selectedVoice = use.dataset.useVoice;
        saveUiPrefs({ selected_voice: state.selectedVoice }, true);
        renderVoiceSelect();
        renderSelectedVoiceCard();
        renderCustomVoices();
        renderPresetVoices();
        switchTab("studio");
        showToast("Đã chọn giọng đọc.", "success");
        return;
      }
      const edit = e.target.closest("[data-edit-voice]");
      if (edit) {
        const id = edit.dataset.editVoice;
        const v = state.customVoices.find((x) => x.id === id);
        if (!v) return;
        state.editingVoiceId = id;
        $("renameVoiceName").value = v.name;
        $("renameVoiceId").value = v.id;
        openModal("renameVoiceModal");
        return;
      }
      const exp = e.target.closest("[data-export-voice]");
      if (exp) {
        const id = exp.dataset.exportVoice;
        try {
          const resp = await apiFetch(`/api/voices/${encodeURIComponent(id)}/export`);
          const blob = await resp.blob();
          saveBlobToDesktop(blob, `${id}.voice.json`);
        } catch (err) {
          showToast(err.message, "error");
        }
        return;
      }
      const del = e.target.closest("[data-delete-voice]");
      if (del) {
        const id = del.dataset.deleteVoice;
        askConfirm("Xoá giọng nhân bản?", `Hồ sơ "${id}" sẽ bị xoá khỏi máy tính.`, async () => {
          try {
            await apiFetch(`/api/voices/${encodeURIComponent(id)}`, { method: "DELETE" });
            showToast("Đã xoá giọng nhân bản.", "success");
            refreshVoices();
          } catch (err) {
            showToast(err.message, "error");
          }
        });
      }
    });
    $("saveRenameVoiceBtn").addEventListener("click", async () => {
      if (!state.editingVoiceId) return;
      try {
        await apiFetch(`/api/voices/${encodeURIComponent(state.editingVoiceId)}`, {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name: $("renameVoiceName").value.trim(),
            new_id: $("renameVoiceId").value.trim(),
          }),
        });
        closeModal("renameVoiceModal");
        showToast("Đã lưu thay đổi giọng.", "success");
        refreshVoices();
      } catch (e) {
        showToast(e.message, "error");
      }
    });
    $("importVoiceJsonInput").addEventListener("change", async (e) => {
      const file = e.target.files?.[0];
      if (!file) return;
      try {
        const json = JSON.parse(await file.text());
        await apiFetch("/api/voices/import", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(json),
        });
        showToast("Đã nhập hồ sơ giọng thành công.", "success");
        refreshVoices();
      } catch (err) {
        showToast(err.message || "Tệp JSON không hợp lệ.", "error");
      }
      e.target.value = "";
    });

    // Clone tab + drag-handle trimmer
    wireTrimCanvasInteractions();
    const dz = $("cloneDropzone");
    dz.addEventListener("click", () => $("cloneFileInput").click());
    dz.addEventListener("dragover", (e) => {
      e.preventDefault();
      dz.classList.add("dragover");
    });
    dz.addEventListener("dragleave", () => dz.classList.remove("dragover"));
    dz.addEventListener("drop", (e) => {
      e.preventDefault();
      dz.classList.remove("dragover");
      const file = e.dataTransfer?.files?.[0];
      if (file) setCloneRefFile(file, file.name);
    });
    $("cloneFileInput").addEventListener("change", (e) => {
      const file = e.target.files?.[0];
      if (file) setCloneRefFile(file, file.name);
      e.target.value = "";
    });
    $("clearCloneRefBtn").addEventListener("click", () => {
      stopTrimPreview();
      state.cloneRefBlob = null;
      state.cloneRefName = "";
      state.cloneAudioBuffer = null;
      state.cloneTrimPeaks = null;
      state.cloneDuration = 0;
      $("cloneTrimWrap").style.display = "none";
      $("cloneDropTitle").textContent = "Chọn file âm thanh có sẵn";
    });
    $("recordMicBtn").addEventListener("click", toggleMicRecord);
    $("trimPlayBtn").addEventListener("click", toggleTrimPreview);
    $("trimAutoSuggestBtn").addEventListener("click", () => {
      if (!state.cloneAudioBuffer) return;
      stopTrimPreview();
      state.trimStart = state.recommendedStart;
      state.trimEnd = state.recommendedEnd;
      drawTrimCanvas();
      updateTrimReadout();
      showToast(
        `Đã chọn đoạn rõ nhất (${formatSecLabel(state.trimStart)} → ${formatSecLabel(state.trimEnd)}).`,
        "info"
      );
    });
    $("trimSelectAllBtn").addEventListener("click", () => {
      if (!state.cloneDuration) return;
      stopTrimPreview();
      state.trimStart = 0;
      state.trimEnd = state.cloneDuration;
      drawTrimCanvas();
      updateTrimReadout();
    });
    $("cloneCandidatesSlider").addEventListener("input", (e) => {
      $("cloneCandidatesVal").textContent = e.target.value;
    });
    $("cloneTestBtn").addEventListener("click", async () => {
      if (!state.cloneRefBlob) return showToast("Hãy thu âm hoặc chọn file mẫu trước.", "error");
      $("cloneTestBtn").disabled = true;
      $("cloneTestIcon").innerHTML = icon("spinner", "icon-sm");
      try {
        const slicedBlob = getTrimmedCloneWavBlob();
        const fd = new FormData();
        fd.append("audio", slicedBlob, state.cloneAudioBuffer ? "trimmed_ref.wav" : state.cloneRefName || "ref.wav");
        fd.append("input", $("cloneTestText").value.trim());
        fd.append("denoise", $("cloneDenoiseToggle").checked ? "true" : "false");
        fd.append("ref_codes", $("cloneRefCodesToggle").checked ? "true" : "false");
        fd.append("candidates", $("cloneCandidatesSlider").value);
        const resp = await apiFetch("/api/clone/test", { method: "POST", body: fd });
        const blob = await resp.blob();
        const secs = resp.headers.get("x-clone-secs");
        $("secsResultBox").style.display = "flex";
        $("secsScoreVal").textContent = secs ? `${Math.round(Number(secs) * 100)}%` : "Tốt";
        await loadAndPlayTrack({
          blob,
          url: URL.createObjectURL(blob),
          temporary: true,
          title: "Nghe thử giọng vừa tạo",
          sub: `${state.cloneRefName} (${formatSecLabel(state.trimEnd - state.trimStart)})`,
          fileName: "clone_preview.wav",
          metrics: secs ? [`Giống ${Math.round(Number(secs) * 100)}%`] : [],
        });
      } catch (e) {
        showToast(e.message, "error");
      } finally {
        $("cloneTestBtn").disabled = false;
        $("cloneTestIcon").innerHTML = icon("play", "icon-sm");
      }
    });
    $("cloneSaveBtn").addEventListener("click", async () => {
      if (!state.cloneRefBlob) return showToast("Hãy thu âm hoặc chọn file mẫu trước.", "error");
      const name = $("cloneNameInput").value.trim();
      if (!name) return showToast("Hãy đặt tên cho giọng mới.", "error");
      $("cloneSaveBtn").disabled = true;
      $("cloneSaveIcon").innerHTML = icon("spinner", "icon-sm");
      try {
        const slicedBlob = getTrimmedCloneWavBlob();
        const fd = new FormData();
        fd.append("audio", slicedBlob, state.cloneAudioBuffer ? "trimmed_ref.wav" : state.cloneRefName || "ref.wav");
        fd.append("name", name);
        fd.append("id", $("cloneIdInput").value.trim());
        fd.append("denoise", $("cloneDenoiseToggle").checked ? "true" : "false");
        fd.append("ref_codes", $("cloneRefCodesToggle").checked ? "true" : "false");
        const resp = await apiFetch("/api/clone/save", { method: "POST", body: fd });
        const data = await resp.json();
        showToast(`Đã lưu giọng "${data.name}".`, "success");
        await refreshVoices();
        state.selectedVoice = data.id;
        saveUiPrefs({ selected_voice: state.selectedVoice }, true);
        renderVoiceSelect();
        renderSelectedVoiceCard();
        switchTab("voices");
      } catch (e) {
        showToast(e.message, "error");
      } finally {
        $("cloneSaveBtn").disabled = false;
        $("cloneSaveIcon").innerHTML = icon("check", "icon-sm");
      }
    });

    // Audio player dock
    const audio = $("globalAudio");
    $("dockPlayBtn").addEventListener("click", () => {
      if (audio.paused) audio.play().catch(() => {});
      else audio.pause();
    });
    audio.addEventListener("play", () => {
      $("dockPlayIcon").innerHTML = icon("pause");
    });
    audio.addEventListener("pause", () => {
      $("dockPlayIcon").innerHTML = icon("play");
    });
    audio.addEventListener("ended", () => {
      $("dockPlayIcon").innerHTML = icon("play");
      drawWaveform();
    });
    audio.addEventListener("timeupdate", () => {
      $("dockCurrentTime").textContent = formatClock(audio.currentTime);
      $("dockTotalTime").textContent = formatClock(audio.duration);
      drawWaveform();
    });
    $("dockWaveform").addEventListener("click", (e) => {
      if (!audio.duration) return;
      const rect = e.target.getBoundingClientRect();
      const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
      audio.currentTime = ratio * audio.duration;
    });
    $("dockRateSelect").addEventListener("change", (e) => {
      audio.playbackRate = Number(e.target.value || 1);
    });
    $("dockDownloadBtn").addEventListener("click", () => {
      if (!state.currentTrack) return;
      saveBlobToDesktop(state.currentTrack.blob, state.currentTrack.fileName || "vieneu_audio.wav");
    });
    window.addEventListener("beforeunload", flushUiPrefs);
  }

  // Heartbeat for Linux non-webview fallback lifecycle
  function startHeartbeat() {
    if (window.__VIENEU_PREVIEW_ADAPTER__ || !SESSION_TOKEN) return;
    const ping = () => fetch("/api/heartbeat", { method: "POST", headers: authHeaders() }).catch(() => {});
    ping();
    setInterval(ping, 5000);
    window.addEventListener("beforeunload", () => {
      try {
        navigator.sendBeacon(apiUrl("/api/window-closed"));
      } catch {}
    });
  }

  // Expose progress hooks for offline preview adapter
  window.__VIENEU_RENDER_DL__ = renderDownloadProgress;
  window.__VIENEU_RENDER_SYNTH__ = renderSynthButtonProgress;
  window.__VIENEU_REFRESH_ALL__ = () => {
    refreshStatus();
    refreshVoices();
  };

  // Boot
  if (window.__VIENEU_WINDOW_CHROME__) {
    document.documentElement.setAttribute("data-window-chrome", window.__VIENEU_WINDOW_CHROME__);
  }
  hydrateIcons();
  applyTheme(state.theme);
  wireEvents();
  updateComposerStats();
  requestAnimationFrame(moveTabIndicator);
  ensureDownloadEvents();
  ensureSynthEvents();
  refreshStatus().then(() => refreshVoices());
  startTelemetryLoop();
  setTimeout(() => checkForUpdates(true), 1200);
  startHeartbeat();
})();
