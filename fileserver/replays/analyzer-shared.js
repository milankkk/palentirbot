(function () {
  "use strict";

  const LAST_SESSION_KEY = "osu_analyzer_last_session_v1";
  const MAX_OSR_BYTES = 5 * 1024 * 1024;
  const KEY_M1 = 1;
  const KEY_M2 = 2;
  const KEY_K1 = 4;
  const KEY_K2 = 8;

  // In osu!stable .osr frames, pressing K1 sets K1|M1 (5) and pressing K2 sets K2|M2 (10).
  // Normalize to the actual physical pressed keys so keyboard presses never light up mouse keys.
  function normalizeKeys(raw) {
    const k = raw | 0;
    const k1 = k & KEY_K1;
    const k2 = k & KEY_K2;
    const m1 = k1 ? 0 : (k & KEY_M1);
    const m2 = k2 ? 0 : (k & KEY_M2);
    return k1 | k2 | m1 | m2;
  }

  const MAX_SESSION_MEM_CACHE = 6;
  const sessionMemCache = new Map();

  function putSessionMemCache(prepared) {
    if (!prepared || !prepared.session_id) return;
    if (sessionMemCache.has(prepared.session_id)) {
      sessionMemCache.delete(prepared.session_id);
    }
    sessionMemCache.set(prepared.session_id, prepared);
    while (sessionMemCache.size > MAX_SESSION_MEM_CACHE) {
      const oldestKey = sessionMemCache.keys().next().value;
      if (oldestKey === undefined) break;
      sessionMemCache.delete(oldestKey);
    }
  }

  function escapeHtml(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatTimeMs(ms, withDecimals) {
    const neg = ms < 0;
    const abs = Math.max(0, Math.abs(Number(ms) || 0));
    const totalSec = Math.floor(abs / 1000);
    const min = Math.floor(totalSec / 60);
    const sec = totalSec % 60;
    const prefix = neg ? "-" : "";
    const base = prefix + min + ":" + String(sec).padStart(2, "0");
    if (!withDecimals) return base;
    const rem = Math.floor(abs % 1000);
    return base + "." + String(rem).padStart(3, "0");
  }

  function arrayBufferToBase64(buffer) {
    if (window.OsuRenderShared && typeof window.OsuRenderShared.arrayBufferToBase64 === "function") {
      return window.OsuRenderShared.arrayBufferToBase64(buffer);
    }
    const bytes = new Uint8Array(buffer);
    const chunkSize = 0x8000;
    const chunks = [];
    for (let i = 0; i < bytes.length; i += chunkSize) {
      chunks.push(String.fromCharCode.apply(null, bytes.subarray(i, i + chunkSize)));
    }
    return btoa(chunks.join(""));
  }

  function saveLastSessionMeta(payload) {
    if (!payload || !payload.session_id) return;
    try {
      const meta = {
        id: payload.session_id,
        title: (payload.beatmap && payload.beatmap.full_title) || "Replay",
        player: (payload.replay && payload.replay.player) || "Unknown",
        mods: (payload.replay && payload.replay.mods) || "NM",
        misses: Array.isArray(payload.misses) ? payload.misses.length : 0,
        savedAt: Date.now(),
      };
      localStorage.setItem(LAST_SESSION_KEY, JSON.stringify(meta));
    } catch (_) {}
  }

  function loadLastSessionMeta() {
    try {
      const raw = localStorage.getItem(LAST_SESSION_KEY);
      if (!raw) return null;
      const meta = JSON.parse(raw);
      if (!meta || !meta.id) return null;
      if (Date.now() - (meta.savedAt || 0) > 24 * 60 * 60 * 1000) return null;
      return meta;
    } catch (_) {
      return null;
    }
  }

  function clearLastSessionMeta() {
    try {
      localStorage.removeItem(LAST_SESSION_KEY);
    } catch (_) {}
  }

  function getVerdictMeta(verdict, isSliderbreak) {
    if (isSliderbreak || verdict === "sliderbreak") {
      return { label: "Sliderbreak", cls: "sliderbreak", color: "#fb923c" };
    }
    switch (verdict) {
      case "misaim":
        return { label: "Misaim", cls: "misaim", color: "#f87171" };
      case "misclick":
        return { label: "Misclick", cls: "misclick", color: "#fbbf24" };
      case "notelock":
        return { label: "Notelock", cls: "notelock", color: "#c084fc" };
      default:
        return { label: "Miss", cls: "misaim", color: "#f87171" };
    }
  }

  function prepareAnalysis(payload) {
    if (!payload || payload._prepared) return payload;
    const objects = Array.isArray(payload.objects) ? payload.objects : [];
    const clicks = Array.isArray(payload.clicks) ? payload.clicks : [];
    const hits = Array.isArray(payload.hits) ? payload.hits : [];
    const misses = Array.isArray(payload.misses) ? payload.misses : [];
    const strains = Array.isArray(payload.strains) ? payload.strains : [];

    for (let i = 0; i < objects.length; i++) {
      const obj = objects[i];
      if (!Array.isArray(obj.curve)) obj.curve = [];
      if (!Array.isArray(obj.ticks)) obj.ticks = [];
      if (obj.kind === "slider" && obj.curve.length >= 2) {
        const cum = new Float32Array(obj.curve.length);
        let acc = 0;
        cum[0] = 0;
        for (let k = 1; k < obj.curve.length; k++) {
          const dx = obj.curve[k].x - obj.curve[k - 1].x;
          const dy = obj.curve[k].y - obj.curve[k - 1].y;
          acc += Math.hypot(dx, dy);
          cum[k] = acc;
        }
        obj._cumLen = cum;
        obj._totalLen = acc;
      }
    }

    const hitByObj = new Map();
    for (let i = 0; i < hits.length; i++) {
      hitByObj.set(hits[i].object_index, hits[i]);
    }
    const missByObj = new Map();
    for (let i = 0; i < misses.length; i++) {
      missByObj.set(misses[i].object_index, misses[i]);
    }

    const clickLen = clicks.length;
    const pK1 = new Uint32Array(clickLen + 1);
    const pK2 = new Uint32Array(clickLen + 1);
    const pM1 = new Uint32Array(clickLen + 1);
    const pM2 = new Uint32Array(clickLen + 1);
    for (let i = 0; i < clickLen; i++) {
      const b = normalizeKeys(clicks[i].pressed || 0);
      pK1[i + 1] = pK1[i] + ((b & KEY_K1) ? 1 : 0);
      pK2[i + 1] = pK2[i] + ((b & KEY_K2) ? 1 : 0);
      pM1[i + 1] = pM1[i] + ((b & KEY_M1) ? 1 : 0);
      pM2[i + 1] = pM2[i] + ((b & KEY_M2) ? 1 : 0);
    }

    const hitLen = hits.length;
    const h300 = new Uint32Array(hitLen + 1);
    const h100 = new Uint32Array(hitLen + 1);
    const h50 = new Uint32Array(hitLen + 1);
    const hMiss = new Uint32Array(hitLen + 1);
    const hSb = new Uint32Array(hitLen + 1);
    for (let i = 0; i < hitLen; i++) {
      const j = hits[i].judgment;
      h300[i + 1] = h300[i] + (j === "hit300" ? 1 : 0);
      h100[i + 1] = h100[i] + (j === "hit100" ? 1 : 0);
      h50[i + 1] = h50[i] + (j === "hit50" ? 1 : 0);
      hMiss[i + 1] = hMiss[i] + (j === "miss" ? 1 : 0);
      hSb[i + 1] = hSb[i] + (j === "sliderbreak" ? 1 : 0);
    }

    let maxStrain = 0.001;
    for (let i = 0; i < strains.length; i++) {
      if (strains[i].total > maxStrain) maxStrain = strains[i].total;
    }

    payload._prepared = {
      hitByObj,
      missByObj,
      pK1,
      pK2,
      pM1,
      pM2,
      h300,
      h100,
      h50,
      hMiss,
      hSb,
      maxStrain,
    };
    return payload;
  }

  function lowerBound(arr, target, getter) {
    let lo = 0;
    let hi = arr.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      const v = getter ? getter(arr[mid]) : arr[mid];
      if (v < target) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  function upperBound(arr, target, getter) {
    let lo = 0;
    let hi = arr.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      const v = getter ? getter(arr[mid]) : arr[mid];
      if (v <= target) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  function interpolateCursor(frames, timeMs) {
    if (!frames || !frames.t || !frames.t.length) {
      return { x: 256, y: 192, keys: 0, frameIdx: 0 };
    }
    const tArr = frames.t;
    const len = tArr.length;
    const idx = lowerBound(tArr, timeMs);
    if (idx <= 0) {
      return { x: frames.x[0], y: frames.y[0], keys: frames.k[0], frameIdx: 0 };
    }
    if (idx >= len) {
      const last = len - 1;
      return { x: frames.x[last], y: frames.y[last], keys: frames.k[last], frameIdx: last };
    }
    const i0 = idx - 1;
    const t0 = tArr[i0];
    const t1 = tArr[idx];
    const span = t1 - t0;
    const frac = span > 0.0001 ? Math.max(0, Math.min(1, (timeMs - t0) / span)) : 0;
    return {
      x: frames.x[i0] + (frames.x[idx] - frames.x[i0]) * frac,
      y: frames.y[i0] + (frames.y[idx] - frames.y[i0]) * frac,
      keys: frames.k[i0],
      frameIdx: i0,
    };
  }

  function sliderPosAtProgress(obj, u) {
    const curve = obj.curve;
    if (!curve || !curve.length) return { x: obj.x, y: obj.y };
    if (curve.length === 1 || !obj._cumLen || obj._totalLen <= 0.0001) {
      return { x: curve[0].x, y: curve[0].y };
    }
    const clamped = Math.max(0, Math.min(1, u));
    const target = clamped * obj._totalLen;
    const cum = obj._cumLen;
    let lo = 1;
    let hi = cum.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (cum[mid] < target) lo = mid + 1;
      else hi = mid;
    }
    const d0 = cum[lo - 1];
    const d1 = cum[lo];
    const frac = Math.abs(d1 - d0) > 1e-4 ? Math.max(0, Math.min(1, (target - d0) / (d1 - d0))) : 0;
    const p0 = curve[lo - 1];
    const p1 = curve[lo];
    return {
      x: p0.x + (p1.x - p0.x) * frac,
      y: p0.y + (p1.y - p0.y) * frac,
    };
  }

  function sliderPosAtTime(obj, timeMs) {
    if (obj.kind !== "slider" || !obj.slides) return { x: obj.x, y: obj.y };
    const totalDur = Math.max(1, obj.end_time - obj.start_time);
    const norm = Math.max(0, Math.min(1, (timeMs - obj.start_time) / totalDur));
    const totalSpan = norm * obj.slides;
    let spanIdx = Math.floor(totalSpan);
    let u = totalSpan - spanIdx;
    if (spanIdx >= obj.slides) {
      spanIdx = obj.slides - 1;
      u = 1;
    }
    if (spanIdx % 2 === 1) u = 1 - u;
    return sliderPosAtProgress(obj, u);
  }

  function getLiveKeyCounts(analysis, timeMs) {
    const p = analysis._prepared;
    if (!p) return { k1: 0, k2: 0, m1: 0, m2: 0 };
    const cnt = upperBound(analysis.clicks, timeMs, (c) => c.time);
    return {
      k1: p.pK1[cnt],
      k2: p.pK2[cnt],
      m1: p.pM1[cnt],
      m2: p.pM2[cnt],
    };
  }

  function getLiveHitCounts(analysis, timeMs) {
    const p = analysis._prepared;
    if (!p) {
      return { c300: 0, c100: 0, c50: 0, miss: 0, sb: 0, combo: 0, accuracy: 100 };
    }
    const cnt = upperBound(analysis.hits, timeMs, (h) => h.time);
    const c300 = p.h300[cnt];
    const c100 = p.h100[cnt];
    const c50 = p.h50[cnt];
    const miss = p.hMiss[cnt];
    const sb = p.hSb[cnt];
    const combo = cnt > 0 ? analysis.hits[cnt - 1].combo_after : 0;
    const total = c300 + c100 + c50 + miss + sb;
    const accuracy = total > 0
      ? ((c300 * 300 + c100 * 100 + c50 * 50 + sb * 100) / (total * 300)) * 100
      : 100;
    return { c300, c100, c50, miss, sb, combo, accuracy };
  }

  async function analyzeOsrFile(file) {
    if (!file) throw new Error("No replay file selected.");
    if (!/\.osr$/i.test(file.name || "")) {
      throw new Error("Only .osr replay files are supported.");
    }
    if (file.size <= 0) throw new Error("Replay file is empty.");
    if (file.size > MAX_OSR_BYTES) {
      throw new Error("Replay file exceeds the 5 MB limit.");
    }
    const buf = await file.arrayBuffer();
    const osr_base64 = arrayBufferToBase64(buf);
    const res = await fetch("/api/analyzer/analyze", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ filename: file.name, osr_base64 }),
    });
    const data = await res.json().catch(() => null);
    if (!res.ok || !data || !data.ok || !data.analysis) {
      const msg = (data && data.error)
        || ("Failed to analyze replay" + (res.status && !res.ok ? " (HTTP " + res.status + ")" : "") + ".");
      const err = new Error(msg);
      err.status = res.status;
      throw err;
    }

    const prepared = prepareAnalysis(data.analysis);
    putSessionMemCache(prepared);
    saveLastSessionMeta(prepared);
    return prepared;
  }

  async function analyzeScoreUrl(scoreUrl) {
    const trimmed = String(scoreUrl || "").trim();
    if (!trimmed) throw new Error("Paste an osu! score URL or score ID.");
    const res = await fetch("/api/analyzer/analyze", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ score_url: trimmed }),
    });
    const data = await res.json().catch(() => null);
    if (!res.ok || !data || !data.ok || !data.analysis) {
      const msg = (data && data.error)
        || ("Failed to fetch or analyze osu! score" + (res.status && !res.ok ? " (HTTP " + res.status + ")" : "") + ".");
      const err = new Error(msg);
      err.status = res.status;
      throw err;
    }
    const prepared = prepareAnalysis(data.analysis);
    putSessionMemCache(prepared);
    saveLastSessionMeta(prepared);
    return prepared;
  }

  async function fetchSession(sessionId) {
    const id = String(sessionId || "").trim();
    if (!id) throw new Error("Missing analysis session ID.");
    if (sessionMemCache.has(id)) {
      const hit = sessionMemCache.get(id);
      sessionMemCache.delete(id);
      sessionMemCache.set(id, hit);
      return hit;
    }
    const res = await fetch("/api/analyzer/session/" + encodeURIComponent(id), {
      credentials: "same-origin",
      cache: "no-store",
    });
    const data = await res.json().catch(() => null);
    if (!res.ok || !data || !data.ok || !data.analysis) {
      const msg = (data && data.error)
        || ("Analysis session expired or not found" + (res.status && !res.ok ? " (HTTP " + res.status + ")" : "") + ".");
      const err = new Error(msg);
      err.status = res.status;
      throw err;
    }
    const prepared = prepareAnalysis(data.analysis);
    putSessionMemCache(prepared);
    saveLastSessionMeta(prepared);
    return prepared;
  }

  function updateUrlParams(updates) {
    try {
      const url = new URL(location.href);
      Object.keys(updates).forEach((k) => {
        if (updates[k] == null || updates[k] === "") url.searchParams.delete(k);
        else url.searchParams.set(k, String(updates[k]));
      });
      history.replaceState(null, "", url.pathname + url.search + url.hash);
    } catch (_) {}
  }

  function clearUrlQuery() {
    try {
      history.replaceState(null, "", location.pathname);
    } catch (_) {}
  }

  function initAnalyzerNav(activeSessionId) {
    document.querySelectorAll("[data-replays-link]").forEach((el) => {
      const rel = el.getAttribute("data-replays-link");
      if (rel) el.setAttribute("href", rel);
    });

    // Only propagate ?id= across Replay <-> Miss tabs when a replay is actively open in this page.
    // The Hub link (/analyzer) NEVER carries ?id=, so returning to Hub always starts fresh.
    document.querySelectorAll("[data-anl-link]").forEach((el) => {
      const base = el.getAttribute("data-anl-link");
      if (!base) return;
      if (base === "/analyzer" || !activeSessionId) {
        el.setAttribute("href", base);
      } else {
        el.setAttribute("href", base + "?id=" + encodeURIComponent(activeSessionId));
      }
    });
  }

  // =========================================================================
  // Exact osuMissAnalyzer HiDPI Canvas Renderer (shared by Inspector & Grid)
  // =========================================================================
  function getHitWindowColor(dtMs, beatmap, darkMode) {
    const a = Math.abs(dtMs);
    if (a <= beatmap.hit_window_300) return "#38d6ff";
    if (a <= beatmap.hit_window_100) return "#4ade80";
    if (a <= beatmap.hit_window_50) return "#facc15";
    return darkMode ? "rgba(226, 232, 240, 0.72)" : "rgba(45, 55, 72, 0.72)";
  }

  function drawArrowhead(ctx, ax, ay, bx, by, size, color) {
    const dx = bx - ax;
    const dy = by - ay;
    const len = Math.hypot(dx, dy);
    if (len < 0.5) return;
    const ux = dx / len;
    const uy = dy / len;
    const px = -uy;
    const py = ux;
    ctx.beginPath();
    ctx.moveTo(bx, by);
    ctx.lineTo(bx - ux * size + px * size * 0.55, by - uy * size + py * size * 0.55);
    ctx.lineTo(bx - ux * size - px * size * 0.55, by - uy * size - py * size * 0.55);
    ctx.closePath();
    ctx.fillStyle = color;
    ctx.fill();
  }

  function drawMissSnapshot(canvas, analysis, missIdx, opts) {
    if (!canvas || !analysis || !analysis.misses || !analysis.misses[missIdx]) return null;
    const options = Object.assign(
      {
        zoom: 1.0,
        windowMs: 500,
        themeMode: "dark",
        outlineOnly: false,
        showSliders: true,
        showArrows: true,
        showDistLine: true,
        compact: false,
      },
      opts || {}
    );

    const miss = analysis.misses[missIdx];
    const map = analysis.beatmap;
    const objects = analysis.objects;
    const frames = analysis.frames;
    const clicks = analysis.clicks;

    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const cssW = canvas.clientWidth || (options.compact ? 240 : 520);
    const cssH = canvas.clientHeight || cssW;
    const pxW = Math.round(cssW * dpr);
    const pxH = Math.round(cssH * dpr);
    if (canvas.width !== pxW || canvas.height !== pxH) {
      canvas.width = pxW;
      canvas.height = pxH;
    }

    const ctx = canvas.getContext("2d");
    ctx.save();
    ctx.scale(dpr, dpr);

    let darkMode = options.themeMode !== "light";
    let bgColor = darkMode ? "#0b0e14" : "#f5f7fb";
    if (options.themeMode === "site") {
      const theme = window.OsuRenderShared ? window.OsuRenderShared.getActiveTheme() : null;
      darkMode = !theme || theme.mode !== "light";
      const cs = getComputedStyle(document.documentElement);
      bgColor = cs.getPropertyValue("--player-frame-bg").trim() || (darkMode ? "#1e232d" : "#f5f7fb");
      if (!darkMode) bgColor = cs.getPropertyValue("--surface").trim() || "#f5f7fb";
    }

    ctx.fillStyle = bgColor;
    ctx.fillRect(0, 0, cssW, cssH);

    const radius = map.radius || 36.5;
    const viewHalf = (radius * 4.4) / Math.max(0.4, Math.min(3.5, options.zoom));
    const minSide = Math.min(cssW, cssH);
    const scale = minSide / (viewHalf * 2);
    const cx = miss.x;
    const cy = miss.y;

    const toX = (ox) => cssW * 0.5 + (ox - cx) * scale;
    const toY = (oy) => cssH * 0.5 + (oy - cy) * scale;
    const inView = (ox, oy, pad) =>
      Math.abs(ox - cx) <= viewHalf * (cssW / minSide) + pad &&
      Math.abs(oy - cy) <= viewHalf * (cssH / minSide) + pad;

    const pfX = toX(0);
    const pfY = toY(0);
    const pfW = 512 * scale;
    const pfH = 384 * scale;
    ctx.strokeStyle = darkMode ? "rgba(148, 163, 184, 0.28)" : "rgba(71, 85, 105, 0.28)";
    ctx.lineWidth = 1.5;
    ctx.strokeRect(pfX, pfY, pfW, pfH);

    ctx.strokeStyle = darkMode ? "rgba(148, 163, 184, 0.08)" : "rgba(71, 85, 105, 0.09)";
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(cssW * 0.5, 0);
    ctx.lineTo(cssW * 0.5, cssH);
    ctx.moveTo(0, cssH * 0.5);
    ctx.lineTo(cssW, cssH * 0.5);
    ctx.stroke();

    const focusT = miss.time;
    const winMs = Math.max(150, Math.min(2000, options.windowMs));
    const rPx = radius * scale;

    const startObjIdx = Math.max(0, lowerBound(objects, focusT - winMs - 1200, (o) => o.end_time));
    const endObjIdx = upperBound(objects, focusT + winMs, (o) => o.start_time);

    if (options.showSliders) {
      for (let i = startObjIdx; i < endObjIdx; i++) {
        const obj = objects[i];
        if (obj.kind !== "slider" || !obj.curve || obj.curve.length < 2) continue;
        if (obj.end_time < focusT - winMs || obj.start_time > focusT + winMs) continue;
        const isTarget = obj.index === miss.object_index;
        const dt = Math.abs(obj.start_time - focusT);
        const alpha = isTarget ? 0.55 : Math.max(0.12, 0.36 * (1 - dt / (winMs + 250)));

        ctx.save();
        ctx.lineCap = "round";
        ctx.lineJoin = "round";
        ctx.beginPath();
        ctx.moveTo(toX(obj.curve[0].x), toY(obj.curve[0].y));
        for (let k = 1; k < obj.curve.length; k++) {
          ctx.lineTo(toX(obj.curve[k].x), toY(obj.curve[k].y));
        }
        ctx.strokeStyle = isTarget
          ? (miss.is_sliderbreak ? "rgba(251, 146, 60, 0.65)" : "rgba(248, 113, 113, 0.6)")
          : (darkMode ? `rgba(148, 163, 184, ${alpha * 0.75})` : `rgba(71, 85, 105, ${alpha * 0.7})`);
        ctx.lineWidth = rPx * 2;
        ctx.stroke();

        if (!options.outlineOnly) {
          ctx.strokeStyle = darkMode
            ? `rgba(30, 41, 59, ${isTarget ? 0.62 : alpha * 0.7})`
            : `rgba(226, 232, 240, ${isTarget ? 0.72 : alpha * 0.7})`;
          ctx.lineWidth = Math.max(1, rPx * 1.84);
          ctx.stroke();
        }

        if (obj.ticks && obj.ticks.length) {
          for (let ti = 0; ti < obj.ticks.length; ti++) {
            const tk = obj.ticks[ti];
            ctx.beginPath();
            ctx.arc(toX(tk.x), toY(tk.y), tk.is_repeat ? Math.max(3, rPx * 0.16) : Math.max(2, rPx * 0.1), 0, Math.PI * 2);
            ctx.fillStyle = tk.is_repeat ? "#fbbf24" : (darkMode ? "rgba(248,250,252,0.72)" : "rgba(30,41,59,0.72)");
            ctx.fill();
          }
        }
        ctx.restore();
      }
    }

    const targetAccent = miss.is_sliderbreak ? "#fb923c" : "#f87171";
    for (let i = startObjIdx; i < endObjIdx; i++) {
      const obj = objects[i];
      if (obj.kind === "spinner") continue;
      if (obj.end_time < focusT - winMs || obj.start_time > focusT + winMs) continue;
      if (!inView(obj.x, obj.y, radius * 1.5)) continue;
      const isTarget = obj.index === miss.object_index;
      const dt = Math.abs(obj.start_time - focusT);
      const fade = isTarget ? 1.0 : Math.max(0.22, 0.65 * (1 - dt / (winMs + 150)));
      const ox = toX(obj.x);
      const oy = toY(obj.y);

      ctx.beginPath();
      ctx.arc(ox, oy, rPx, 0, Math.PI * 2);
      if (!options.outlineOnly) {
        if (isTarget) {
          ctx.fillStyle = miss.is_sliderbreak ? "rgba(251, 146, 60, 0.22)" : "rgba(248, 113, 113, 0.22)";
        } else {
          ctx.fillStyle = darkMode ? `rgba(148, 163, 184, ${fade * 0.16})` : `rgba(71, 85, 105, ${fade * 0.14})`;
        }
        ctx.fill();
      }
      ctx.lineWidth = isTarget ? Math.max(2.2, rPx * 0.08) : Math.max(1.3, rPx * 0.045);
      ctx.strokeStyle = isTarget
        ? targetAccent
        : (darkMode ? `rgba(203, 213, 225, ${fade * 0.72})` : `rgba(51, 65, 85, ${fade * 0.65})`);
      ctx.stroke();

      if (!options.compact || isTarget) {
        const fontPx = Math.max(10, Math.min(26, rPx * 0.6));
        ctx.font = `700 ${fontPx}px 'Segoe UI', system-ui, sans-serif`;
        ctx.textAlign = "center";
        ctx.textBaseline = "middle";
        ctx.fillStyle = isTarget
          ? (darkMode ? "#ffffff" : "#0f172a")
          : (darkMode ? `rgba(226, 232, 240, ${fade * 0.75})` : `rgba(30, 41, 59, ${fade * 0.7})`);
        ctx.fillText(String(obj.combo_number || ""), ox, oy);
      }
    }

    if (miss.is_sliderbreak) {
      const tx = toX(miss.x);
      const ty = toY(miss.y);
      ctx.save();
      ctx.setLineDash([4, 4]);
      ctx.beginPath();
      ctx.arc(tx, ty, rPx, 0, Math.PI * 2);
      ctx.strokeStyle = "#fb923c";
      ctx.lineWidth = 2.2;
      ctx.stroke();
      ctx.restore();
    }

    const tArr = frames.t;
    const fStart = Math.max(0, lowerBound(tArr, focusT - winMs) - 1);
    const fEnd = Math.min(tArr.length - 1, upperBound(tArr, focusT + winMs));
    let distSinceArrow = 0;
    const lineW = options.compact ? 1.5 : 2.2;

    for (let i = fStart; i < fEnd; i++) {
      const x0 = frames.x[i], y0 = frames.y[i], t0 = tArr[i];
      const x1 = frames.x[i + 1], y1 = frames.y[i + 1], t1 = tArr[i + 1];
      if (!inView(x0, y0, 40) && !inView(x1, y1, 40)) continue;
      const midT = (t0 + t1) * 0.5;
      const dt = midT - focusT;
      const col = getHitWindowColor(dt, map, darkMode);
      const ax = toX(x0), ay = toY(y0);
      const bx = toX(x1), by = toY(y1);

      ctx.beginPath();
      ctx.moveTo(ax, ay);
      ctx.lineTo(bx, by);
      ctx.strokeStyle = col;
      ctx.lineWidth = lineW;
      ctx.lineCap = "round";
      ctx.stroke();

      const segOsu = Math.hypot(x1 - x0, y1 - y0);
      distSinceArrow += segOsu;
      if (options.showArrows && !options.compact && distSinceArrow >= 14 && Math.abs(dt) > 35 && segOsu > 0.5) {
        distSinceArrow = 0;
        drawArrowhead(ctx, ax, ay, bx, by, Math.max(4.5, Math.min(8, 4.5 * Math.sqrt(scale))), col);
      }
    }

    const cStart = lowerBound(clicks, focusT - winMs, (c) => c.time);
    const cEnd = upperBound(clicks, focusT + winMs, (c) => c.time);
    for (let i = cStart; i < cEnd; i++) {
      const c = clicks[i];
      if (!inView(c.x, c.y, 24)) continue;
      const px = toX(c.x);
      const py = toY(c.y);
      const dt = c.time - focusT;
      const col = getHitWindowColor(dt, map, darkMode);
      const cr = options.compact ? 3.5 : 5.5;
      ctx.beginPath();
      ctx.arc(px, py, cr, 0, Math.PI * 2);
      ctx.strokeStyle = col;
      ctx.lineWidth = options.compact ? 1.5 : 2.1;
      ctx.stroke();

      if (!options.compact && Math.abs(dt) <= map.hit_window_50 * 1.4) {
        const nb = normalizeKeys(c.pressed);
        const keyTxt = (nb & KEY_K1) ? "K1" : (nb & KEY_K2) ? "K2" : (nb & KEY_M1) ? "M1" : "M2";
        ctx.font = "700 10px ui-monospace, SFMono-Regular, Menlo, monospace";
        ctx.textAlign = "left";
        ctx.textBaseline = "bottom";
        ctx.fillStyle = col;
        ctx.fillText(`${keyTxt} ${dt >= 0 ? "+" : ""}${Math.round(dt)}ms`, px + 7, py - 4);
      }
    }

    const exactX = toX(miss.cursor_at_time_x);
    const exactY = toY(miss.cursor_at_time_y);
    const targetX = toX(miss.x);
    const targetY = toY(miss.y);

    if (options.showDistLine && !options.compact) {
      const dist = Math.hypot(miss.cursor_at_time_x - miss.x, miss.cursor_at_time_y - miss.y);
      if (dist > 4) {
        ctx.save();
        ctx.setLineDash([4, 3]);
        ctx.beginPath();
        ctx.moveTo(targetX, targetY);
        ctx.lineTo(exactX, exactY);
        ctx.strokeStyle = "rgba(248, 113, 113, 0.72)";
        ctx.lineWidth = 1.4;
        ctx.stroke();
        ctx.restore();
      }
    }

    ctx.beginPath();
    ctx.arc(exactX, exactY, options.compact ? 4 : 5.8, 0, Math.PI * 2);
    ctx.fillStyle = "#ef4444";
    ctx.fill();
    ctx.lineWidth = 1.6;
    ctx.strokeStyle = "#ffffff";
    ctx.stroke();

    if (!options.compact) {
      const hudBg = darkMode ? "rgba(15, 23, 42, 0.78)" : "rgba(255, 255, 255, 0.88)";
      const hudText = darkMode ? "#f1f5f9" : "#0f172a";
      const hudDim = darkMode ? "#94a3b8" : "#475569";

      const topLeft = `#${missIdx + 1} · ${formatTimeMs(miss.display_time_ms, true)}`;
      ctx.font = "700 12px ui-monospace, SFMono-Regular, Menlo, monospace";
      const tlW = ctx.measureText(topLeft).width + 18;
      ctx.fillStyle = hudBg;
      roundRect(ctx, 10, 10, tlW, 25, 7);
      ctx.fill();
      ctx.fillStyle = hudText;
      ctx.textAlign = "left";
      ctx.textBaseline = "middle";
      ctx.fillText(topLeft, 19, 22.5);

      const vm = getVerdictMeta(miss.verdict, miss.is_sliderbreak);
      const trW = ctx.measureText(vm.label).width + 18;
      ctx.fillStyle = hudBg;
      roundRect(ctx, cssW - trW - 10, 10, trW, 25, 7);
      ctx.fill();
      ctx.fillStyle = vm.color;
      ctx.textAlign = "center";
      ctx.fillText(vm.label, cssW - trW * 0.5 - 10, 22.5);

      const parts = [];
      if (miss.closest_click_ms != null) {
        parts.push(`${miss.closest_click_ms >= 0 ? "+" : ""}${Math.round(miss.closest_click_ms)}ms`);
      }
      if (miss.closest_distance_off != null && miss.closest_distance_off > 0.05) {
        parts.push(`${miss.closest_distance_off.toFixed(1)}px off`);
      }
      if (miss.combo_before > 0) parts.push(`${miss.combo_before}x combo`);
      const blText = parts.length ? parts.join(" · ") : miss.detail;
      ctx.font = "600 11.5px 'Segoe UI', system-ui, sans-serif";
      const blW = Math.min(cssW - 20, ctx.measureText(blText).width + 18);
      ctx.fillStyle = hudBg;
      roundRect(ctx, 10, cssH - 34, blW, 24, 7);
      ctx.fill();
      ctx.fillStyle = hudDim;
      ctx.textAlign = "left";
      ctx.fillText(blText, 19, cssH - 22);
    }

    ctx.restore();
    return { scale, cx, cy, cssW, cssH };
  }

  function roundRect(ctx, x, y, w, h, r) {
    ctx.beginPath();
    ctx.moveTo(x + r, y);
    ctx.arcTo(x + w, y, x + w, y + h, r);
    ctx.arcTo(x + w, y + h, x, y + h, r);
    ctx.arcTo(x, y + h, x, y, r);
    ctx.arcTo(x, y, x + w, y, r);
    ctx.closePath();
  }

  function exportCanvasPng(canvas, filename) {
    if (!canvas) return;
    canvas.toBlob((blob) => {
      if (!blob) return;
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = filename || "miss-analysis.png";
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1500);
    }, "image/png");
  }

  function bindOsrDrop(dropEl, fileInputEl, onFile) {
    if (fileInputEl) {
      fileInputEl.addEventListener("change", () => {
        const f = fileInputEl.files && fileInputEl.files[0];
        if (f) onFile(f);
        fileInputEl.value = "";
      });
    }
    if (dropEl) {
      dropEl.addEventListener("click", (e) => {
        if (e.target && (e.target.tagName === "INPUT" || e.target.tagName === "BUTTON" || e.target.tagName === "A")) return;
        if (fileInputEl) fileInputEl.click();
      });
      dropEl.addEventListener("dragover", (e) => {
        e.preventDefault();
        dropEl.classList.add("dragover");
      });
      dropEl.addEventListener("dragleave", () => {
        dropEl.classList.remove("dragover");
      });
      dropEl.addEventListener("drop", (e) => {
        e.preventDefault();
        dropEl.classList.remove("dragover");
        const f = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
        if (f) onFile(f);
      });
    }

    window.addEventListener("dragover", (e) => {
      if (e.dataTransfer && e.dataTransfer.types && Array.from(e.dataTransfer.types).includes("Files")) {
        e.preventDefault();
      }
    });
    window.addEventListener("drop", (e) => {
      if (dropEl && dropEl.contains(e.target)) return;
      const files = e.dataTransfer && e.dataTransfer.files;
      if (!files || !files.length) return;
      e.preventDefault();
      for (let i = 0; i < files.length; i++) {
        if (/\.osr$/i.test(files[i].name)) {
          onFile(files[i]);
          return;
        }
      }
      if (window.OsuRenderShared) {
        window.OsuRenderShared.showGlobalToast("Drop a .osr replay file to analyze.", true);
      }
    });
  }

  window.OsuAnalyzer = {
    KEY_M1,
    KEY_M2,
    KEY_K1,
    KEY_K2,
    normalizeKeys,
    escapeHtml,
    formatTimeMs,
    getVerdictMeta,
    prepareAnalysis,
    lowerBound,
    upperBound,
    interpolateCursor,
    sliderPosAtProgress,
    sliderPosAtTime,
    getLiveKeyCounts,
    getLiveHitCounts,
    analyzeOsrFile,
    analyzeScoreUrl,
    fetchSession,
    saveLastSessionMeta,
    loadLastSessionMeta,
    clearLastSessionMeta,
    updateUrlParams,
    clearUrlQuery,
    initAnalyzerNav,
    getHitWindowColor,
    drawMissSnapshot,
    exportCanvasPng,
    bindOsrDrop,
  };
})();
