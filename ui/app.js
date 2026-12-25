const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];

let S = {};
let sources = { displays: [], windows: [] };
let devices = { microphones: [], cameras: [] };
const thumbs = new Map();
let state = 'idle';
let prompterOpen = false;
let prompterPlaying = false;
let lastErrorShown = '';
let reachedRecording = false;
function showError(msg, prefix = '') {
  msg = trError(msg);
  if (!msg || msg === lastErrorShown) return;
  lastErrorShown = msg;
  toast(prefix + msg, 'err', 8000);
  setTimeout(() => { if (lastErrorShown === msg) lastErrorShown = ''; }, 3000);
}

// ------------------------------------------------------------------ quality presets
const PRESETS = {
  maximum:  { label: 'Maximum',  desc: 'Native resolution · 60 fps · HEVC', resolution: 'native', fps: 60, codec: 'hevc' },
  high:     { label: 'High',     desc: 'Up to 1080p · 60 fps · H.264',      resolution: '1080',   fps: 60, codec: 'h264', tag: 'Default' },
  balanced: { label: 'Balanced', desc: 'Up to 1080p · 30 fps · HEVC',       resolution: '1080',   fps: 30, codec: 'hevc' },
  small:    { label: 'Small',    desc: 'Up to 720p · 30 fps · HEVC',        resolution: '720',    fps: 30, codec: 'hevc' },
};
const RES_LABEL = { native: 'Native', 2160: '4K', 1440: '1440p', 1080: '1080p', 720: '720p' };

/** Which preset the current manual settings correspond to (or 'custom'). */
function matchPreset(s) {
  for (const [k, p] of Object.entries(PRESETS)) {
    if (p.resolution === String(s.resolution || 'native') && p.fps === Number(s.fps) && p.codec === s.codec) return k;
  }
  return 'custom';
}

/** Same math as capture::fit_resolution in Rust. */
function fitResolution(w, h, res) {
  const short = { 2160: 2160, 1440: 1440, 1080: 1080, 720: 720 }[res];
  if (!short) return [w, h];
  const long = (short * 16) / 9;
  const [lw, sh] = w >= h ? [w, h] : [h, w];
  const k = Math.min(long / lw, short / sh, 1);
  return [w * k, h * k];
}
const even = (v) => { const n = Math.max(2, Math.round(v)); return n - (n % 2); };

/** Pixel size of the current source before the quality cap (null if unknown). */
function sourcePixels() {
  const disp = (id) => sources.displays.find((d) => d.id === id) || sources.displays[0];
  if (S.mode === 'display') { const d = disp(S.display_id); return d ? [d.pixel_width, d.pixel_height, false] : null; }
  if (S.mode === 'area') {
    const d = disp(areaDisplayId());
    if (!S.area || !d) return null;
    const k = d.pixel_width / d.width;
    return [S.area.width * k, S.area.height * k, false];
  }
  const w = sources.windows.find((x) => x.id === S.window_id);
  const main = sources.displays.find((d) => d.is_main) || sources.displays[0];
  if (!w || !main) return null;
  const k = main.pixel_width / main.width; // windows report points; assume the main display's scale
  return [w.width * k, w.height * k, true];
}

function outputLabel() {
  const src = sourcePixels();
  const fps = Number(S.fps) || 60;
  if (!src) return `${tr(RES_LABEL[S.resolution || 'native'])} · ${I18N.ltr(`${fps} fps`)}`;
  const [w, h] = fitResolution(src[0], src[1], S.resolution || 'native');
  return I18N.ltr(`${src[2] ? '≈ ' : ''}${even(w)} × ${even(h)} · ${fps} fps`);
}

async function applyPreset(key) {
  const p = PRESETS[key];
  if (!p) return;
  await save({ quality: key, resolution: p.resolution, fps: p.fps, codec: p.codec });
  renderQuality();
}

/** Saves a manual quality change and re-derives which preset (if any) it matches. */
async function saveQuality(patch) {
  const next = { ...S, ...patch };
  await save({ ...patch, quality: matchPreset(next) });
  renderQuality();
}

function renderQuality() {
  const q = S.quality && (PRESETS[S.quality] || S.quality === 'custom') ? S.quality : matchPreset(S);
  // Record page quick picker
  const sel = $('#qualitySelect');
  if (sel) {
    sel.innerHTML = Object.entries(PRESETS).map(([k, p]) => `<option value="${k}">${tr(p.label)}</option>`).join('') +
      (q === 'custom' ? `<option value="custom">${tr('Custom')}</option>` : '');
    sel.value = q;
    sel.onchange = () => applyPreset(sel.value);
    $('#qualityOut').textContent = outputLabel();
  }
  // Settings page cards
  const grid = $('#presetGrid');
  if (grid) {
    grid.innerHTML = Object.entries(PRESETS).map(([k, p]) => `
      <button class="preset ${q === k ? 'on' : ''}" data-k="${k}" role="radio" aria-checked="${q === k}">
        <div class="t">${tr(p.label)}${p.tag ? `<span class="tag">${tr(p.tag)}</span>` : ''}</div>
        <div class="d">${tr(p.desc)}</div>
      </button>`).join('') + `
      <div class="preset custom ${q === 'custom' ? 'on' : ''}" role="radio" aria-checked="${q === 'custom'}">
        <div class="t">${tr('Custom')}</div>
        <div class="d">${q === 'custom' ? `${tr(RES_LABEL[S.resolution || 'native'])} · ${I18N.ltr(`${S.fps} fps · ${S.codec === 'hevc' ? 'HEVC' : 'H.264'}`)}` : tr('Change any setting below')}</div>
      </div>`;
    $$('.preset[data-k]', grid).forEach((b) => (b.onclick = () => applyPreset(b.dataset.k)));
    $('#resSelect').value = String(S.resolution || 'native');
    $('#resSelect').onchange = (e) => saveQuality({ resolution: e.target.value });
    bindSeg($('#codecSeg'), S.codec, (v) => saveQuality({ codec: v }));
    bindSeg($('#fpsSeg'), S.fps, (v) => saveQuality({ fps: Number(v) }));
  }
}

// ------------------------------------------------------------------ helpers
const debounce = (fn, ms = 300) => {
  let t;
  const d = (...a) => { clearTimeout(t); t = setTimeout(() => fn(...a), ms); };
  d.cancel = () => clearTimeout(t);
  return d;
};

async function save(patch) {
  S = await invoke('set_settings', { patch });
  renderSummary();
  return S;
}

function toast(msg, kind = 'info', ms = 4200) {
  const el = document.createElement('div');
  el.className = 'toast' + (kind === 'err' ? ' err' : '');
  el.innerHTML = icon(kind === 'err' ? 'alert' : 'info') + `<span></span>`;
  el.querySelector('span').textContent = msg;
  $('#toasts').appendChild(el);
  setTimeout(() => { el.style.transition = 'opacity .3s'; el.style.opacity = '0'; }, ms);
  setTimeout(() => el.remove(), ms + 350);
}

function fmtTime(s) {
  s = Math.max(0, Math.round(s));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  return (h ? h + ':' + String(m).padStart(2, '0') : m) + ':' + String(sec).padStart(2, '0');
}
const numFmt = (d) => new Intl.NumberFormat(I18N.locale, { minimumFractionDigits: d, maximumFractionDigits: d });
function fmtSize(b) {
  if (b > 1e9) return I18N.ltr(numFmt(2).format(b / 1e9) + ' GB');
  if (b > 1e6) return I18N.ltr(numFmt(1).format(b / 1e6) + ' MB');
  return I18N.ltr(Math.max(1, Math.round(b / 1e3)) + ' KB');
}
function fmtDate(ms) {
  const d = new Date(ms);
  return d.toLocaleDateString(I18N.locale, { month: 'short', day: 'numeric' }) + (I18N.lang === 'ar' ? '، ' : ', ') +
    d.toLocaleTimeString(I18N.locale, { hour: 'numeric', minute: '2-digit' });
}
const displayName = (d) => (d.builtin ? tr('Built-in Display') : d.number ? tr('Display {n}', { n: d.number }) : d.name);
function esc(s) { return String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])); }

function bindSeg(el, current, onPick) {
  const paint = (v) => $$('button', el).forEach((b) => b.classList.toggle('on', String(b.dataset.v) === String(v)));
  paint(current);
  el.onclick = (e) => {
    const b = e.target.closest('button');
    if (!b) return;
    paint(b.dataset.v);
    onPick(b.dataset.v);
  };
  return paint;
}

function bindSwitch(id, value, onChange) {
  const el = $('#' + id);
  el.checked = !!value;
  el.onchange = () => onChange(el.checked);
  return el;
}

/** Purple fill up to the slider thumb. */
function paintRange(el) {
  const min = Number(el.min || 0), max = Number(el.max || 100);
  el.style.setProperty('--fill', (((Number(el.value) - min) / (max - min || 1)) * 100).toFixed(1) + '%');
}
function paintRanges() { $$('input[type=range]').forEach(paintRange); }
document.addEventListener('input', (e) => { if (e.target.matches?.('input[type=range]')) paintRange(e.target); }, true);

function bindRange(id, value, fmt, onInput) {
  const el = $('#' + id);
  const out = $('#' + id + 'Val');
  if (el.dataset.dragging === '1') return el; // don't fight the user mid-drag
  el.value = value;
  paintRange(el);
  el.onpointerdown = () => (el.dataset.dragging = '1');
  el.onpointerup = el.onpointercancel = () => (el.dataset.dragging = '');
  el.onchange = () => (el.dataset.dragging = '');
  if (!el.dataset.upHooked) { el.dataset.upHooked = '1'; window.addEventListener('pointerup', () => (el.dataset.dragging = '')); }
  if (out) out.textContent = fmt(Number(value));
  const persist = debounce(onInput, 150);
  el._cancelSave = persist.cancel;
  el.oninput = () => { if (out) out.textContent = fmt(Number(el.value)); persist(Number(el.value)); };
  return el;
}

// thumbnail loader with limited concurrency
const thumbQueue = [];
let thumbActive = 0;
function loadThumb(kind, id, width = 360) {
  const key = kind + ':' + id;
  if (thumbs.has(key)) return Promise.resolve(thumbs.get(key));
  return new Promise((resolve) => {
    thumbQueue.push({ kind, id, width, key, resolve });
    pumpThumbs();
  });
}
let mainShown = false;
function pumpThumbs() {
  while (mainShown && thumbActive < 3 && thumbQueue.length) {
    const job = thumbQueue.shift();
    thumbActive++;
    invoke('thumbnail', { kind: job.kind, id: job.id, maxWidth: job.width })
      .then((url) => { thumbs.set(job.key, url); job.resolve(url); })
      .catch(() => job.resolve(null))
      .finally(() => { thumbActive--; pumpThumbs(); });
  }
}

// ------------------------------------------------------------------ navigation
const PAGE_TITLES = { record: 'New Recording', prompter: 'Teleprompter', library: 'Library', courses: 'Courses', settings: 'Settings' };
function go(page) {
  $('#pageTitle').textContent = PAGE_TITLES[page] ? tr(PAGE_TITLES[page]) : 'Cuecast';
  $$('.nav-item').forEach((n) => n.classList.toggle('active', n.dataset.page === page));
  $$('.page').forEach((p) => p.classList.toggle('active', p.id === 'page-' + page));
  if (page === 'library') loadLibrary();
  if (page === 'settings') renderSettings();
  requestAnimationFrame(paintRanges);
  startMeter(false);
  syncLive();
  if (page === 'record') refreshLists();
}
$$('.nav-item').forEach((n) => (n.onclick = () => go(n.dataset.page)));

// ------------------------------------------------------------------ sources
function setMode(mode, persist = true) {
  $$('.mode').forEach((m) => {
    m.classList.toggle('active', m.dataset.mode === mode);
    m.setAttribute('aria-selected', String(m.dataset.mode === mode));
  });
  $('#srcDisplay').classList.toggle('hidden', mode !== 'display');
  $('#srcWindow').classList.toggle('hidden', mode !== 'window');
  $('#srcArea').classList.toggle('hidden', mode !== 'area');
  if (persist) save({ mode });
  if (mode === 'area') renderArea();
  renderStage();
}
$$('.mode').forEach((m) => (m.onclick = () => setMode(m.dataset.mode)));

async function loadSources() {
  try {
    sources = await invoke('list_sources');
  } catch (e) {
    sources = { displays: [], windows: [] };
    console.warn(e);
  }
  if (sources.displays.length && !sources.displays.find((d) => d.id === S.display_id)) {
    await save({ display_id: sources.displays[0].id });
  }
  // A selected area whose display was disconnected (or shrank) is no longer valid.
  if (S.area && sources.displays.length) {
    const d = sources.displays.find((x) => x.id === S.area.display_id);
    if (!d || S.area.width > d.width + 1 || S.area.height > d.height + 1) await save({ area: null });
  }
  renderDisplays();
  renderWindows();
  renderArea();
  renderSummary();
}

function renderDisplays() {
  const list = $('#displayList');
  if (!sources.displays.length) {
    list.innerHTML = `<div class="muted">${tr('No displays available — check Screen Recording permission.')}</div>`;
    return;
  }
  list.innerHTML = sources.displays.map((d) => `
    <button class="source ${d.id === S.display_id ? 'active' : ''}" data-id="${d.id}">
      <div class="thumb" data-thumb="display:${d.id}"><div class="ph">${icon('monitor')}</div></div>
      <div class="check">${icon('check')}</div>
      <div class="meta"><div style="min-width:0">
        <div class="name">${esc(displayName(d))}${d.is_main ? ' · ' + tr('Main') : ''}</div>
        <div class="sub">${I18N.ltr(`${d.pixel_width} × ${d.pixel_height}`)}</div>
      </div></div>
    </button>`).join('');
  $$('.source', list).forEach((el) => (el.onclick = () => {
    $$('.source', list).forEach((x) => x.classList.remove('active'));
    el.classList.add('active');
    save({ display_id: Number(el.dataset.id) });
  }));
  sources.displays.forEach((d) => fillThumb('display', d.id, 1280));
}

function fillThumb(kind, id, w) {
  loadThumb(kind, id, w).then((url) => {
    if (!url) return;
    $$(`[data-thumb="${kind}:${id}"]`).forEach((t) => { t.style.backgroundImage = `url(${url})`; t.innerHTML = ''; });
    if (kind === 'display' && id === areaDisplayId()) $('#areaPreview').style.backgroundImage = `url(${url})`;
    renderStage();
  });
}

// Large preview of the selected display or window.
const stageCache = new Map();
function renderStage() {
  const stage = $('#stage');
  if (!stage || !S.mode) return;
  stage.classList.toggle('hidden', S.mode === 'area');
  let key = null, name = '', ic = 'monitor';
  if (S.mode === 'display') {
    const d = sources.displays.find((x) => x.id === S.display_id);
    if (d) { key = 'display:' + d.id; name = displayName(d); }
  } else if (S.mode === 'window') {
    const w = sources.windows.find((x) => x.id === S.window_id);
    ic = 'window';
    if (w) { key = 'window:' + w.id; name = w.app || w.title || tr('Window'); }
  }
  $('#stageName').innerHTML = name ? icon(ic) + esc(name) : '';
  const failed = !!key && stageCache.get(key) === 'none';
  const url = key && !failed && (stageCache.get(key) || (S.mode === 'display' ? thumbs.get(key) : null));
  if (key && !stageCache.has(key) && S.mode === 'window') {
    // Window thumbnails in the list are small; fetch a sharper one for the preview.
    stageCache.set(key, null);
    invoke('thumbnail', { kind: 'window', id: Number(key.split(':')[1]), maxWidth: 1280 })
      .then((u) => { stageCache.set(key, u || 'none'); renderStage(); })
      .catch(() => { stageCache.set(key, 'none'); renderStage(); });
  }
  $('#stagePh').innerHTML = icon(ic) + `<span>${tr(failed ? 'No preview available' : key ? 'Loading preview…' : S.mode === 'window' ? 'Choose a window below' : 'Choose a display below')}</span>`;
  $('#stageImg').style.backgroundImage = url ? `url(${url})` : '';
  stage.classList.toggle('has-img', !!url);
  syncLive();
}

// ------------------------------------------------------------------ live preview
// The large preview (and the area picture) is a live capture of what a recording
// would show, camera bubble included. It runs only while the Record page can be
// seen and nothing is being recorded; until its first picture the still one shows.
const live = { key: '', token: 0, chain: Promise.resolve(), retry: 0 };
let liveBlocked = '';   // a source that just failed: wait for the next check to try again

function liveSource() {
  if (!mainShown || state !== 'idle' || document.hidden || !recordPageActive()) return null;
  if (S.mode === 'window') {
    const w = sources.windows.find((x) => x.id === S.window_id);
    return w ? { kind: 'window', id: w.id, size: `${Math.round(w.width)}x${Math.round(w.height)}` } : null;
  }
  const id = S.mode === 'area' ? areaDisplayId() : S.display_id;
  const d = sources.displays.find((x) => x.id === id);
  return d ? { kind: 'display', id: d.id, size: `${d.width}x${d.height}` } : null;
}

/** Starts, switches or stops the live preview to match what is chosen. */
function syncLive(force = false) {
  const src = liveSource();
  // In a window preview the bubble's size is part of the picture.
  const cam = S.camera_enabled ? (S.mode === 'window' ? `${S.camera_shape}${S.camera_size}` : 'on') : '';
  const key = src ? [src.kind, src.id, src.size, S.mode, cam, S.show_cursor].join('|') : '';
  if (key === live.key && !force) return;
  if (key && key === liveBlocked && !force) return;
  live.key = key;
  liveBlocked = '';
  const token = ++live.token;
  // One after another, so an older start can never replace a newer one.
  live.chain = live.chain.then(async () => {
    if (token !== live.token) return;
    if (!src) { hideLive(); await invoke('preview_stop').catch(() => {}); return; }
    let id = 0;
    try { id = await invoke('preview_start', { kind: src.kind, id: src.id }); } catch { /* handled below */ }
    if (token === live.token) runLive(id, token, S.mode === 'area' ? $('#areaLive') : $('#stageLive'), key);
  });
}

async function runLive(id, token, canvas, key) {
  let after = 0, shown = false;
  const other = canvas.id === 'areaLive' ? $('#stageLive') : $('#areaLive');
  while (id && token === live.token) {
    let buf;
    try { buf = await invoke('preview_frame', { id, after }); } catch { break; }
    if (token !== live.token) return;
    if (!buf.byteLength) break; // ended, for example the window was closed
    after = new DataView(buf).getUint32(0, true);
    if (buf.byteLength <= 4) continue; // nothing changed on screen
    let pic;
    try { pic = await createImageBitmap(new Blob([new Uint8Array(buf, 4)], { type: 'image/jpeg' })); } catch { continue; }
    if (token === live.token) {
      if (canvas.width !== pic.width || canvas.height !== pic.height) { canvas.width = pic.width; canvas.height = pic.height; }
      canvas.getContext('2d').drawImage(pic, 0, 0);
      if (!shown) {
        shown = true;
        canvas.classList.remove('hidden');
        other.classList.add('hidden');
        if (canvas.id === 'stageLive') { $('#stage').classList.add('live'); $('#stageState').textContent = tr('Live'); }
      }
    }
    pic.close();
  }
  if (token !== live.token) return;
  // It failed or ended by itself: show the still picture; the next check retries.
  hideLive();
  live.key = '';
  liveBlocked = key;
}
function hideLive() {
  $('#stageLive').classList.add('hidden');
  $('#areaLive').classList.add('hidden');
  $('#stage').classList.remove('live');
  $('#stageState').textContent = tr('Preview');
}
I18N.onChange(() => { $('#stageState').textContent = tr($('#stage').classList.contains('live') ? 'Live' : 'Preview'); });
document.addEventListener('visibilitychange', () => { syncLive(); if (!document.hidden) refreshLists(); });

// Screens and windows that open, close or change show up by themselves.
// (In a fixed order: bringing another window to the front changes nothing here.)
const sourcesKey = (s) => JSON.stringify([s.displays, [...s.windows].sort((a, b) => a.id - b.id)]);
let refreshing = false, thumbTurn = 0;
async function refreshLists() {
  if (refreshing || !mainShown || state !== 'idle' || document.hidden || !recordPageActive()) return;
  refreshing = true;
  try {
    const next = await invoke('list_sources').catch(() => null);
    if (!next || !next.displays.length || state !== 'idle') return;
    if (sourcesKey(next) !== sourcesKey(sources)) {
      const displaysChanged = JSON.stringify(next.displays) !== JSON.stringify(sources.displays);
      if (displaysChanged) await loadSources();
      else {
        const focused = document.activeElement?.closest?.('#windowList .source')?.dataset.id;
        sources = next;
        renderWindows();
        if (focused) $(`#windowList .source[data-id="${focused}"]`)?.focus({ preventScroll: true });
        renderSummary();
      }
    }
    liveBlocked = '';
    renderStage();
    // The small pictures: screens every time, windows a few at a time.
    const items = S.mode === 'window'
      ? sources.windows.map((w) => ['window', w.id, 320]) : S.mode === 'display' ? sources.displays.map((d) => ['display', d.id, 1280]) : [];
    const seen = items.filter(([k, id]) => {
      const r = $(`[data-thumb="${k}:${id}"]`)?.getBoundingClientRect();
      return r && r.bottom > 0 && r.top < innerHeight;
    });
    for (let i = 0; i < Math.min(4, seen.length); i++) {
      const [kind, id, width] = seen[(thumbTurn + i) % seen.length];
      const url = await invoke('thumbnail', { kind, id, maxWidth: Math.min(width, 360) }).catch(() => null);
      if (url) paintThumb(kind, id, url);
    }
    thumbTurn += 4;
  } finally { refreshing = false; }
}
function paintThumb(kind, id, url) {
  thumbs.set(`${kind}:${id}`, url);
  $$(`[data-thumb="${kind}:${id}"]`).forEach((t) => { t.style.backgroundImage = `url(${url})`; t.innerHTML = ''; });
}
setInterval(refreshLists, 3000);

function renderWindows() {
  const q = ($('#winSearch').value || '').toLowerCase();
  const list = $('#windowList');
  const wins = sources.windows.filter((w) => !q || (w.title + ' ' + w.app).toLowerCase().includes(q));
  if (!wins.length) {
    list.innerHTML = `<div class="muted" style="padding:20px 4px">${tr(sources.windows.length ? 'No windows match your search.' : 'No windows found. Open an app and press Refresh.')}</div>`;
    return;
  }
  list.innerHTML = wins.map((w) => `
    <button class="source ${w.id === S.window_id ? 'active' : ''}" data-id="${w.id}">
      <div class="thumb" data-thumb="window:${w.id}"><div class="ph">${icon('window')}</div></div>
      <div class="check">${icon('check')}</div>
      <div class="meta"><div style="min-width:0">
        <div class="name">${esc(w.app || tr('Window'))}</div>
        <div class="sub"><bdi>${esc(w.title || tr('Untitled'))}</bdi> · <span dir="ltr">${Math.round(w.width)}×${Math.round(w.height)}</span></div>
      </div></div>
    </button>`).join('');
  $$('.source', list).forEach((el) => (el.onclick = () => {
    $$('.source', list).forEach((x) => x.classList.remove('active'));
    el.classList.add('active');
    save({ window_id: Number(el.dataset.id) });
  }));
  wins.forEach((w) => fillThumb('window', w.id, 320));
}
$('#winSearch').oninput = debounce(renderWindows, 120);
$('#refreshWindows').onclick = async () => {
  [...thumbs.keys()].filter((k) => k.startsWith('window:')).forEach((k) => thumbs.delete(k));
  stageCache.clear();
  await loadSources();
  toast(tr('Window list refreshed'));
};

// ------------------------------------------------------------------ area
function areaDisplayId() { return (S.area && S.area.display_id) || S.display_id; }

function renderArea() {
  const holder = $('#areaDisplays');
  const did = areaDisplayId();
  holder.innerHTML = sources.displays.map((d) => `<button data-v="${d.id}">${esc(displayName(d))}</button>`).join('');
  bindSeg(holder, did, (v) => {
    save({ display_id: Number(v), area: null }).then(renderArea);
  });
  const disp = sources.displays.find((d) => d.id === did) || sources.displays[0];
  if (disp) $('#areaPreview').style.aspectRatio = `${disp.width} / ${disp.height}`;
  $('#areaDisplayName').textContent = disp ? I18N.ltr(`${disp.pixel_width} × ${disp.pixel_height}`) : '';
  const url = disp && thumbs.get('display:' + disp.id);
  $('#areaPreview').style.backgroundImage = url ? `url(${url})` : '';
  if (disp && !url) fillThumb('display', disp.id, 1280);
  syncLive();
  const a = S.area;
  const sel = $('#areaSel');
  if (a && disp && a.display_id === disp.id) {
    sel.classList.remove('hidden');
    sel.style.left = (a.x / disp.width) * 100 + '%';
    sel.style.top = (a.y / disp.height) * 100 + '%';
    sel.style.width = (a.width / disp.width) * 100 + '%';
    sel.style.height = (a.height / disp.height) * 100 + '%';
    const scale = disp.pixel_width / disp.width;
    $('#areaSize').textContent = I18N.ltr(`${Math.round(a.width * scale)} × ${Math.round(a.height * scale)}`);
    $('#areaSub').textContent = tr('Starts at {x}, {y} on {name}', { x: Math.round(a.x), y: Math.round(a.y), name: displayName(disp) });
    $('#pickArea').innerHTML = icon('crop') + tr('Change area');
  } else {
    sel.classList.add('hidden');
    $('#areaSize').textContent = tr('No area selected');
    $('#areaSub').textContent = tr('Drag on screen to choose exactly what to record.');
    $('#pickArea').innerHTML = icon('crop') + tr('Select area on screen');
  }
}
$('#pickArea').onclick = () => invoke('select_area', { displayId: areaDisplayId() ?? null }).catch((e) => toast(trError(e), 'err'));

// ------------------------------------------------------------------ camera
function renderCameraOptions(persist = true) {
  const sel = $('#camSelect');
  sel.innerHTML = devices.cameras.length
    ? devices.cameras.map((c) => `<option value="${esc(c.id)}">${esc(c.name)}</option>`).join('')
    : `<option value="">${tr('No camera found')}</option>`;
  if (S.camera_id && devices.cameras.find((c) => c.id === S.camera_id)) sel.value = S.camera_id;
  else if (devices.cameras[0]) {
    sel.value = devices.cameras[0].id;
    if (persist) save({ camera_id: devices.cameras[0].id, camera_name: devices.cameras[0].name });
  }
  sel.onchange = () => {
    const c = devices.cameras.find((x) => x.id === sel.value);
    save({ camera_id: sel.value, camera_name: c ? c.name : '' });
  };
  paintCamEnabled();
}
function paintCamEnabled() {
  $('#camEnabled').checked = !!S.camera_enabled;
  $('#camOptions').classList.toggle('hidden', !S.camera_enabled);
  $('#camOffHint').textContent = tr(S.camera_enabled ? 'A floating bubble you can drag anywhere.' : 'Add a camera overlay.');
}
$('#camEnabled').onchange = async (e) => {
  const on = e.target.checked;
  await save({ camera_enabled: on });
  paintCamEnabled();
  try {
    if (on) await invoke('open_camera'); else await invoke('close_camera');
    syncLive(true); // the bubble is a new window: include it
  } catch (err) {
    toast(trError(err), 'err');
    // No bubble was opened (a recording started without the camera is running).
    if (on) { await save({ camera_enabled: false }); paintCamEnabled(); }
  }
};

// ------------------------------------------------------------------ microphone + meter
// A live waveform of the selected microphone, shown at the chosen mic volume.
// It runs only while the Record page is in front (so the mic isn't held open in
// the background). Bluetooth headsets drop to call quality while their mic is
// open, so for those it runs only on request (Test), for 10 s.
// Measured by the app itself, never with getUserMedia: WebKit lets one page capture
// at a time, so listening here would cut off the camera bubble's picture.
let meter = { id: 0 };
let meterGen = 0;
let meterTimer = 0;
const WAVE_BARS = 48;
let waveHist = new Array(WAVE_BARS).fill(0);
let meterStats = { since: 0, loud: 0, clip: 0, last: 0 };

function micIsBluetooth() {
  const m = devices.microphones.find((d) => d.id === S.mic_id);
  return !!(m && m.bluetooth);
}
function recordPageActive() {
  return !!document.querySelector('#page-record.active');
}
function meterWanted() {
  return !!S.mic_id && state === 'idle' && !document.hidden && document.hasFocus() && recordPageActive() && !micIsBluetooth();
}
function stopMeter() {
  meterGen++;
  clearTimeout(meterTimer);
  meterTimer = 0;
  if (meter.id) invoke('mic_meter_stop', { id: meter.id }).catch(() => {});
  meter = { id: 0 };
  waveHist.fill(0);
  drawMicWave();
  $('#micTest').textContent = tr('Test');
  setMicStatus(S.mic_id ? tr(micIsBluetooth() ? 'Click Test to check this headset' : 'Paused — click Test to listen') : '', '');
}
function setMicStatus(text, kind) {
  const el = $('#micStatus');
  el.textContent = text;
  el.className = 'mic-status' + (kind ? ' ' + kind : '');
}
function drawMicWave() {
  const c = $('#micWave');
  if (!c) return;
  const r = devicePixelRatio || 1;
  const w = c.clientWidth || 200, h = c.clientHeight || 34;
  if (c.width !== Math.round(w * r)) { c.width = Math.round(w * r); c.height = Math.round(h * r); }
  const g = c.getContext('2d');
  g.setTransform(r, 0, 0, r, 0, 0);
  g.clearRect(0, 0, w, h);
  const step = w / WAVE_BARS, bw = Math.max(2, step - 2);
  for (let i = 0; i < WAVE_BARS; i++) {
    const v = waveHist[i];
    const bh = Math.max(6, v * (h - 2));
    g.fillStyle = v > 0.963 ? '#ff6b61' : v > 0.889 ? '#f5b83d' : v > 0.02 ? '#32c766' : '#55565e';
    g.globalAlpha = 0.45 + 0.55 * (i / WAVE_BARS); // older bars fade
    g.beginPath(); g.roundRect(i * step + (step - bw) / 2, (h - bh) / 2, bw, bh, bw / 2); g.fill();
  }
  g.globalAlpha = 1;
}

/// `manual`: started with the Test button (runs 10 s, also for Bluetooth).
async function startMeter(manual = false) {
  const want = manual ? (!!S.mic_id && state === 'idle' && !document.hidden) : meterWanted();
  $('#micMeterWrap').classList.toggle('hidden', !S.mic_id);
  if (meter.id && want && !manual) return; // already running
  stopMeter();
  if (!want) return;
  const gen = meterGen;
  $('#micTest').textContent = tr('Stop');
  setMicStatus(tr('Listening…'), '');
  // A Test run lasts 10 s and keeps going while you switch apps; then it goes
  // back to the automatic mode.
  if (manual) meterTimer = setTimeout(() => { stopMeter(); startMeter(false); }, 10000);
  try {
    const id = await invoke('mic_meter_start', { mic: S.mic_id });
    if (gen !== meterGen) { invoke('mic_meter_stop', { id }).catch(() => {}); return; } // superseded
    meter = { id };
    meterStats = { since: performance.now(), loud: 0, clip: 0, last: 0 };
    while (gen === meterGen) {
      const level = await invoke('mic_meter_level', { id });
      if (gen !== meterGen) return;
      if (level === null) { stopMeter(); setMicStatus(tr('The microphone was disconnected'), 'bad'); return; }
      showLevel(level * (S.mic_volume ?? 100) / 100); // as it will sound in the recording
      await new Promise((r) => setTimeout(r, 45));
    }
  } catch (e) {
    if (gen !== meterGen) return;
    stopMeter();
    const blocked = String(e) === 'blocked';
    setMicStatus(tr(blocked ? 'Microphone access is blocked' : 'Couldn’t open this microphone'), 'bad');
    if (manual) showError(tr(blocked
      ? 'Microphone access is blocked. Allow it in System Settings → Privacy & Security → Microphone.'
      : 'Couldn’t open this microphone. It may be unplugged or in use by another app.'));
  }
}
function showLevel(peak) {
  const level = Math.min(1, Math.max(0, (20 * Math.log10(peak + 1e-6) + 54) / 54));
  waveHist.shift(); waveHist.push(level);
  drawMicWave();
  // Friendly verdict over the last few seconds.
  const now = performance.now();
  if (peak > 0.012) meterStats.loud = now;
  if (peak >= 0.99) meterStats.clip = now;
  if (now - meterStats.last <= 400) return;
  meterStats.last = now;
  const vol = S.mic_volume ?? 100;
  if (vol === 0) setMicStatus(tr('Muted by the volume slider'), 'warn');
  else if (now - meterStats.clip < 1500) setMicStatus(tr('Too loud — lower the volume'), 'bad');
  else if (now - meterStats.loud < 2500) setMicStatus(tr('Working — sounds good'), 'good');
  else if (now - meterStats.since > 3000) setMicStatus(tr('Very quiet — say something, or check the mic'), 'warn');
}
document.addEventListener('visibilitychange', () => { if (document.hidden) stopMeter(); else startMeter(false); });
window.addEventListener('blur', () => { if (!meterTimer) stopMeter(); });
window.addEventListener('focus', () => startMeter(false));
window.addEventListener('resize', drawMicWave);
// A microphone or camera was plugged in or out: refresh the lists and the meter.
async function refreshDevices() {
  if (!booted || state !== 'idle') return;
  let now;
  try { now = await invoke('list_devices'); } catch { return; }
  if (state !== 'idle' || JSON.stringify(now) === JSON.stringify(devices)) return;
  devices = now;
  renderMics();
  renderCameraOptions();
  renderVolumes();
  renderSummary();
  if (!meter.id) startMeter(false);
}
navigator.mediaDevices?.addEventListener('devicechange', debounce(refreshDevices, 600));
// This page doesn't use the camera or microphone itself, so WebKit may not report
// changes to it: look again whenever the window is used.
window.addEventListener('focus', refreshDevices);
$('#micTest').onclick = () => (meter.id ? stopMeter() : startMeter(true));

function renderMics(persist = true) {
  const sel = $('#micSelect');
  sel.innerHTML = `<option value="default">${tr('System default')}</option>` +
    devices.microphones.map((m) => `<option value="${esc(m.id)}">${esc(m.name)}</option>`).join('');
  // With the microphone off, the list keeps showing the one used last.
  const want = S.mic_id || S.last_mic_id || 'default';
  sel.value = want;
  if (sel.value !== want) {
    // The saved microphone is no longer connected: really switch to the default one.
    sel.value = 'default';
    if (persist) save(S.mic_id ? { mic_id: 'default' } : { last_mic_id: 'default' });
  }
  paintMicOn();
  const btHint = () => {
    const m = devices.microphones.find((d) => d.id === sel.value);
    $('#btHint').classList.toggle('hidden', !(m && m.bluetooth));
  };
  btHint();
  sel.onchange = async () => { await save({ mic_id: sel.value, last_mic_id: sel.value }); paintMicOn(); btHint(); renderVolumes(); startMeter(micIsBluetooth()); };
}
function paintMicOn() {
  $('#micOn').checked = !!S.mic_id;
  $('#micOptions').classList.toggle('hidden', !S.mic_id);
}
$('#micOn').onchange = async (e) => {
  const sel = $('#micSelect');
  await save(e.target.checked ? { mic_id: sel.value || 'default' } : { mic_id: '', last_mic_id: S.mic_id || sel.value });
  paintMicOn();
  renderVolumes();
  renderSummary();
  startMeter(false);
};

// Separate volumes for the microphone and system audio (percent; 100 = as captured).
function renderVolumes() {
  const pct = (v) => (v === 0 ? tr('Muted') : numFmt(0).format(v) + '%');
  const bind = (id, key) => {
    const el = bindRange(id, S[key] ?? 100, pct, async (v) => { await save({ [key]: v }); volHint(); renderSummary(); });
    el.ondblclick = async () => { el._cancelSave?.(); el.value = 100; paintRange(el); $('#' + id + 'Val').textContent = pct(100); await save({ [key]: 100 }); volHint(); renderSummary(); };
  };
  bind('micVol', 'mic_volume');
  bind('sysVol', 'system_volume');
  $('#micVolWrap').classList.toggle('hidden', !S.mic_id);
  $('#sysVolWrap').classList.toggle('hidden', !S.system_audio);
  volHint();
}
function volHint() {
  const custom = (S.mic_id && (S.mic_volume ?? 100) !== 100) || (S.system_audio && (S.system_volume ?? 100) !== 100);
  $('#volHint').classList.toggle('hidden', !custom);
}

// ------------------------------------------------------------------ record panel
function renderRecordPanel() {
  setMode(S.mode || 'display', false);
  bindSwitch('sysAudio', S.system_audio, async (v) => { await save({ system_audio: v }); renderVolumes(); });
  renderVolumes();
  bindSwitch('hideIcons', S.hide_icons, (v) => save({ hide_icons: v }));
  bindSwitch('camMirror', S.camera_mirror, (v) => save({ camera_mirror: v }));
  bindSeg($('#countdownSeg'), S.countdown, (v) => save({ countdown: Number(v) }));
  bindSeg($('#camShape'), S.camera_shape, async (v) => { await save({ camera_shape: v }); invoke('resize_camera'); });
  bindRange('camSize', S.camera_size, (v) => I18N.ltr(v + ' px'), async (v) => { await save({ camera_size: v }); invoke('resize_camera'); });
  $('#prompterOn').onchange = async (e) => {
    try { await invoke(e.target.checked ? 'open_prompter' : 'close_prompter'); }
    catch (err) { e.target.checked = !e.target.checked; showError(err); }
  };
  paintCamEnabled();
}

function renderSummary() {
  const el = $('#summary');
  if (!el || !S.mode) return;
  if ($('#qualityOut')) $('#qualityOut').textContent = outputLabel();
  renderStage();
  const chips = [];
  if (S.mode === 'display') {
    const d = sources.displays.find((x) => x.id === S.display_id);
    chips.push([icon('monitor'), d ? displayName(d) : tr('Display'), true]);
  } else if (S.mode === 'window') {
    const w = sources.windows.find((x) => x.id === S.window_id);
    chips.push([icon('window'), w ? w.app : tr('Pick a window'), true]);
  } else {
    chips.push([icon('crop'), S.area ? tr('{size} area', { size: I18N.ltr(`${Math.round(S.area.width)}×${Math.round(S.area.height)}`) }) : tr('Pick an area'), true]);
  }
  chips.push([icon('camera'), tr('Camera'), !!S.camera_enabled]);
  const mic = S.mic_id ? (S.mic_id === 'default' ? tr('Default mic') : (devices.microphones.find((m) => m.id === S.mic_id) || {}).name || tr('Mic')) : tr('Mic');
  const vol = (v) => ((v ?? 100) === 100 ? '' : ' · ' + ((v ?? 100) === 0 ? tr('muted') : numFmt(0).format(v) + '%'));
  chips.push([icon('mic'), mic + (S.mic_id ? vol(S.mic_volume) : ''), !!S.mic_id]);
  chips.push([icon('speaker'), tr('System audio') + (S.system_audio ? vol(S.system_volume) : ''), !!S.system_audio]);
  if (prompterOpen) chips.push([icon('script'), tr('Prompter'), true]);
  el.innerHTML = chips.map(([i, t, on]) => `<span class="chip ${on ? '' : 'off'}">${i}<span class="tx">${esc(t)}</span></span>`).join('');
}

/** Shows the main window (it may be hidden when started from the shortcut or menu bar). */
function surface() { return invoke('show_main_window').catch(() => {}); }

let starting = false;
/** Starts recording. Returns an error message, or nothing when it started. */
async function startRecording() {
  if (state !== 'idle' || starting) return 'Cuecast is busy.';
  starting = true;
  try { return await startRecordingInner(); } finally { starting = false; }
}
function fail(msg) { showError(msg); return msg; }
async function startRecordingInner() {
  const perms = await invoke('get_permissions');
  if (!perms.screen) {
    await surface(); go('settings');
    return fail(tr('Cuecast needs Screen Recording permission. Allow it in System Settings, then quit and reopen Cuecast.'));
  }
  await refreshDevices(); // a microphone unplugged since the last look
  // Re-check sources so a closed window or unplugged display is caught before the countdown.
  await loadSources();
  if (S.mode === 'window' && !sources.windows.find((w) => w.id === S.window_id)) {
    await surface(); go('record'); setMode('window');
    return fail(tr(S.window_id ? 'That window was closed. Pick another window to record.' : 'Pick a window to record first.'));
  }
  if (S.mode === 'area' && !S.area) {
    await surface(); go('record'); setMode('area');
    return fail(tr('Select an area on screen first.'));
  }
  if (S.mic_id && (perms.microphone === 'denied' || perms.microphone === 'restricted')) {
    await surface(); go('record');
    return fail(tr('Microphone access is blocked. Allow it in System Settings → Privacy & Security → Microphone, or turn the microphone off.'));
  }
  if (S.camera_enabled && (perms.camera === 'denied' || perms.camera === 'restricted')) {
    await surface(); go('record');
    return fail(tr('Camera access is blocked. Allow it in System Settings → Privacy & Security → Camera, or turn the camera off.'));
  }
  if (S.mic_id && perms.microphone === 'prompt') await invoke('request_permission', { kind: 'microphone' });
  if (S.camera_enabled && perms.camera === 'prompt') await invoke('request_permission', { kind: 'camera' });
  const args = {
    mode: S.mode,
    display_id: S.mode === 'area' ? areaDisplayId() : S.display_id,
    window_id: S.window_id,
    area: S.mode === 'area' ? { x: S.area.x, y: S.area.y, width: S.area.width, height: S.area.height } : null,
    mic_id: S.mic_id || null,
    system_audio: !!S.system_audio,
    system_volume: (S.system_volume ?? 100) / 100,
    mic_volume: (S.mic_volume ?? 100) / 100,
    show_cursor: !!S.show_cursor,
    show_clicks: !!S.show_clicks,
    fps: Number(S.fps) || 60,
    codec: S.codec || 'h264',
    format: S.format || 'mp4',
    resolution: String(S.resolution || 'native'),
    camera: !!S.camera_enabled,
    hide_icons: !!S.hide_icons,
    countdown: Number(S.countdown) || 0,
    prompter_auto: !!(S.prompter && S.prompter.auto_start),
  };
  stopMeter();
  state = 'starting';
  syncLive();
  reachedRecording = false;
  $('#recordBtn').disabled = true;
  try {
    await invoke('start_recording', { args });
  } catch (e) {
    state = 'idle';
    startMeter();
    syncLive();
    const msg = String(e);
    // Cancelled during the countdown: the backend's marker starts with a NUL character.
    if (msg.startsWith('\u0000')) return msg;
    return fail(msg);
  } finally {
    $('#recordBtn').disabled = false;
  }
}
$('#recordBtn').onclick = () => startRecording();
$('#openBar').onclick = () => invoke('open_bar').catch(showError);

// ------------------------------------------------------------------ teleprompter page
function words(t) { return (t.trim().match(/\S+/g) || []).length; }
function updateWordStats() {
  const n = words($('#tpText').value);
  $('#tpWords').innerHTML = tr('{n} words', { n: `<b>${n.toLocaleString(I18N.locale)}</b>` });
  $('#tpTime').innerHTML = tr('≈ {t} speaking time', { t: `<b>${fmtTime((n / 140) * 60)}</b>` });
}
// Local edits win: `pendingText` holds text typed but not yet echoed back.
let pendingText = null;
let textTimer = 0;
async function flushText() {
  clearTimeout(textTimer);
  if (pendingText === null) return;
  const text = pendingText;
  await save({ prompter: { text } });
  if (pendingText === text) pendingText = null;
}
$('#tpText').oninput = () => {
  pendingText = $('#tpText').value;
  updateWordStats();
  clearTimeout(textTimer);
  textTimer = setTimeout(flushText, 250);
};
$('#tpText').onblur = flushText;

function renderPrompterControls() {
  const p = S.prompter || {};
  if (pendingText === null && document.activeElement !== $('#tpText') && $('#tpText').value !== p.text) $('#tpText').value = p.text || '';
  updateWordStats();
  bindRange('tpFont', p.font_size, (v) => I18N.ltr(v + ' pt'), (v) => save({ prompter: { font_size: v } }));
  bindRange('tpSpeed', p.speed, (v) => v, (v) => save({ prompter: { speed: v } }));
  bindRange('tpLine', p.line_height, (v) => v.toFixed(2), (v) => save({ prompter: { line_height: v } }));
  bindRange('tpOpacity', p.opacity, (v) => Math.round(v * 100) + '%', (v) => save({ prompter: { opacity: v } }));
  bindSeg($('#tpAlign'), p.align, (v) => save({ prompter: { align: v } }));
  bindSwitch('tpAuto', p.auto_start, (v) => save({ prompter: { auto_start: v } }));
  bindSwitch('tpGuide', p.guide, (v) => save({ prompter: { guide: v } }));
  bindSwitch('tpMirror', p.mirror, (v) => save({ prompter: { mirror: v } }));
}
function paintPrompterButtons() {
  $('#tpOpen').innerHTML = prompterOpen ? icon('eyeoff') + tr('Hide Teleprompter') : icon('eye') + tr('Show Teleprompter');
  $('#tpPlay').innerHTML = prompterPlaying ? icon('pause') + tr('Pause') : icon('play') + tr('Play');
  $('#prompterOn').checked = prompterOpen;
  renderSummary();
}
$('#tpOpen').onclick = async () => { await flushText(); invoke('toggle_prompter'); };
function waitForPrompter(ms = 2000) {
  return new Promise((resolve) => {
    let unlisten = null;
    const done = () => { clearTimeout(t); if (unlisten) unlisten(); resolve(); };
    const t = setTimeout(done, ms);
    // A new window says it's ready; one that was only hidden answers right away.
    Promise.all(['prompter-ready', 'prompter-status'].map((e) => window.__TAURI__.event.once(e, done)))
      .then((u) => { unlisten = () => u.forEach((f) => f()); });
  });
}
let prompterStarting = false;
$('#tpPlay').onclick = async () => {
  if (prompterStarting) return; // a second click would stop it again
  prompterStarting = true;
  try {
    await flushText();
    const status = await invoke('recording_status');
    if (!status.prompter_open) {
      const ready = waitForPrompter();
      await invoke('open_prompter');
      invoke('prompter_control', { action: 'status' });
      await ready;
    }
    await invoke('prompter_control', { action: 'toggle' });
  } catch (e) { showError(e); } finally { prompterStarting = false; }
};
$('#tpRestart').onclick = () => invoke('prompter_control', { action: 'restart' });

// ------------------------------------------------------------------ library
let libraryGen = 0;
/** A video was moved or deleted outside Cuecast: say so and redraw the list. */
const fileGone = (e) => { showError(e); loadLibrary(); };
async function confirmDialog(message) {
  const d = window.__TAURI__.dialog;
  if (d && d.ask) return d.ask(message, { title: 'Cuecast', kind: 'warning', okLabel: tr('Move to Trash'), cancelLabel: tr('Cancel') });
  return confirm(message);
}
async function loadLibrary() {
  const gen = ++libraryGen;
  const files = await invoke('list_recordings');
  if (gen !== libraryGen) return;
  $('#libCount').textContent = files.length || '';
  $('#libSub').textContent = files.length ? tr(files.length > 1 ? '{n} recordings · {dir}' : '{n} recording · {dir}', { n: files.length, dir: I18N.ltr(S.output_dir) }) : I18N.ltr(S.output_dir);
  $('#libEmpty').classList.toggle('hidden', files.length > 0);
  const grid = $('#libGrid');
  grid.innerHTML = files.map((f, i) => `
    <div class="vid" data-i="${i}">
      <div class="thumb" data-open="${i}" role="button" tabindex="0" aria-label="${esc(tr('Play {name}', { name: f.name }))}">${f.kind === 'project' ? `<span class="kind">${icon('project')}${tr('Project')}</span>` : ''}<span class="dur hidden"></span><div class="play"><div>${icon('play')}</div></div></div>
      <div class="info"><div class="n" dir="auto" title="${esc(f.name)}">${esc(f.name)}</div>
        <div class="s"><span>${fmtDate(f.modified)}</span><span>·</span><span>${fmtSize(f.size)}</span></div></div>
      <div class="actions">
        <button class="btn sm ghost" data-export="${i}">${icon('export')}${tr('Export')}</button>
        <button class="btn sm ghost" data-reveal="${i}" aria-label="${esc(tr('Show in Finder'))}" title="${esc(tr('Show in Finder'))}">${icon('folder')}</button>
        <button class="btn sm ghost danger" data-trash="${i}" aria-label="${esc(tr('Delete'))}" title="${esc(tr('Delete'))}">${icon('trash')}</button>
      </div>
    </div>`).join('');
  $$('[data-open]', grid).forEach((el) => {
    el.onclick = () => invoke('open_file', { path: files[el.dataset.open].path }).catch(fileGone);
    el.onkeydown = (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); el.onclick(); } };
  });
  $$('[data-reveal]', grid).forEach((el) => (el.onclick = () => invoke('reveal_file', { path: files[el.dataset.reveal].path }).catch(fileGone)));
  $$('[data-export]', grid).forEach((el) => (el.onclick = () => openExport(files[el.dataset.export].path)));
  $$('[data-trash]', grid).forEach((el) => (el.onclick = async () => {
    const f = files[el.dataset.trash];
    if (!(await confirmDialog(tr(f.kind === 'project' ? 'Move the project “{name}” (its video and separate audio) to the Trash?' : 'Move “{name}” to the Trash?', { name: f.name })))) return;
    try { await invoke('trash_file', { path: f.path }); toast(tr('Moved to Trash')); loadLibrary(); }
    catch (e) { toast(trError(e), 'err'); }
  }));
  const queue = files.map((f, i) => [f, i]);
  const worker = async () => {
    for (let job; (job = queue.shift()); ) {
      if (gen !== libraryGen) return;
      await fillCard(job[0], job[1]);
    }
  };
  const fillCard = async (f, i) => {
    const key = f.path + '|' + f.modified + '|' + f.size;
    let meta = metaCache.get(key);
    if (!meta) { meta = await invoke('recording_meta', { path: f.path }); metaCache.set(key, meta); }
    if (gen !== libraryGen) return; // a newer refresh replaced these cards
    const card = $(`.vid[data-i="${i}"]`, grid);
    if (!card) return;
    const th = $('.thumb', card);
    if (meta.thumbnail) th.style.backgroundImage = `url(${meta.thumbnail})`;
    const dur = $('.dur', card);
    if (meta.duration > 0) { dur.textContent = fmtTime(meta.duration); dur.classList.remove('hidden'); }
  };
  await Promise.all([worker(), worker(), worker()]);
}
const metaCache = new Map();
$('#libRefresh').onclick = loadLibrary;
$('#libFolder').onclick = () => invoke('open_output_dir');

// ------------------------------------------------------------------ settings page
async function renderSettings() {
  // LRM marks keep slashes in place inside the right-to-left truncation container.
  $('#outDir').textContent = '\u200E' + S.output_dir + '\u200E';
  $('#outDir').title = S.output_dir;
  bindSeg($('#langSeg'), S.language || 'system', (v) => save({ language: v }));
  bindSeg($('#fmtSeg'), S.format, (v) => save({ format: v }));
  renderQuality();
  bindSwitch('showCursor', S.show_cursor, (v) => save({ show_cursor: v }));
  bindSwitch('showClicks', S.show_clicks, (v) => save({ show_clicks: v }));
  renderPresence();
  await refreshLoginState();
  renderPermissions();
  renderAiApps();
  if (typeof renderProfileList === 'function') renderProfileList();
  updInfoReady.then(paintUpdates);
}
async function renderAiApps() {
  const info = await invoke('mcp_info');
  const on = !!S.claude_control;
  bindSwitch('mcpOn', on, async (v) => { await save({ claude_control: v }); renderAiApps(); if (v) toast(tr('AI apps can now control Cuecast. Add it to your app below.')); });
  $$('.mcp-row').forEach((r) => r.classList.toggle('hidden', !on));
  const q = (t) => (/^[\w\/.\-]+$/.test(t) ? t : `'${t.replace(/'/g, `'\\''`)}'`);
  const exe = `${q(info.command)} --mcp`;
  const cmds = {
    claude: `claude mcp add --scope user cuecast -- ${exe}`,
    codex: `codex mcp add cuecast -- ${exe}`,
    opencode: `opencode mcp add --global cuecast -- ${exe}`,
  };
  for (const [k, id] of [['claude', 'mcpCmdClaude'], ['codex', 'mcpCmdCodex'], ['opencode', 'mcpCmdOpencode']]) {
    $('#' + id).textContent = cmds[k];
    $('#' + id).title = cmds[k];
  }
  cmds.desktop = JSON.stringify({ cuecast: { command: info.command, args: info.args } }, null, 2).slice(2, -2).replace(/^ {2}/gm, '');
  $$('[data-mcp-copy]').forEach((b) => {
    const k = b.dataset.mcpCopy;
    b.onclick = () => copyText(cmds[k], k === 'desktop'
      ? tr('Copied. Paste it inside "mcpServers" and restart Claude.')
      : tr('Command copied. Paste it in Terminal, then start a new session.'));
  });
}
async function copyText(t, done) {
  try { await navigator.clipboard.writeText(t); }
  catch {
    const ta = document.createElement('textarea'); ta.value = t; document.body.appendChild(ta); ta.select();
    document.execCommand('copy'); ta.remove();
  }
  toast(done);
}

// ------------------------------------------------------------------ open at login, menu bar and Dock
const LOGIN_HINTS = {
  on: 'Opens hidden when you log in to your Mac',
  off: 'Opens hidden when you log in to your Mac',
  approval: 'Needs your approval in System Settings → General → Login Items',
};
let loginBusy = false;
let loginFailed = false;
function paintLoginState(st) {
  $('#openAtLogin').checked = st === 'on';
  $('#openAtLoginHint').textContent = tr(LOGIN_HINTS[st] || LOGIN_HINTS.off);
  $('#openLoginItems').classList.toggle('hidden', st !== 'approval' && !loginFailed);
}
async function refreshLoginState() {
  if (loginBusy) return;
  const st = await invoke('get_open_at_login').catch(() => 'off');
  if (!loginBusy) paintLoginState(st);
}
$('#openAtLogin').onchange = async (e) => {
  const el = e.target;
  loginBusy = true;
  el.disabled = true;
  let st;
  try {
    st = await invoke('set_open_at_login', { enabled: el.checked });
    loginFailed = false;
  } catch (err) {
    loginFailed = true;
    st = await invoke('get_open_at_login').catch(() => 'off');
    toast(tr('Couldn’t change Open at login.') + ' ' + err, 'err', 9000);
  } finally {
    loginBusy = false;
    el.disabled = false;
  }
  paintLoginState(st);
};
$('#openLoginItems').onclick = () => invoke('open_login_items');
listen('open-at-login', (e) => { if (!loginBusy) paintLoginState(String(e.payload)); });
listen('login-error', (e) => {
  loginFailed = true;
  go('settings');
  toast(tr('Couldn’t change Open at login.') + ' ' + e.payload, 'err', 9000);
});
window.addEventListener('focus', refreshLoginState);

function renderPresence() {
  const menuBar = S.show_in_menu_bar !== false;
  const dock = S.show_in_dock !== false;
  $('#showMenuBar').checked = menuBar;
  $('#showDock').checked = dock;
  $('#showMenuBar').disabled = menuBar && !dock;
  $('#showDock').disabled = dock && !menuBar;
  $('#showMenuBarHint').textContent = tr(menuBar && !dock ? 'Stays on while Cuecast is hidden from the Dock' : 'Cuecast’s icon in the menu bar');
  $('#showDockHint').textContent = tr(dock && !menuBar ? 'Stays on while Cuecast is hidden from the menu bar' : 'Cuecast’s icon in the Dock');
}
async function setPresence(menuBar, dock) {
  try {
    S = await invoke('set_presence', { menuBar, dock });
  } catch (err) {
    toast(tr(String(err)), 'err');
  }
  renderPresence();
}
$('#showMenuBar').onchange = (e) => setPresence(e.target.checked, S.show_in_dock !== false);
$('#showDock').onchange = (e) => setPresence(S.show_in_menu_bar !== false, e.target.checked);
$('#outReveal').onclick = () => invoke('open_output_dir');
$('#outChange').onclick = async () => {
  let dir = null;
  try {
    if (window.__TAURI__.dialog) dir = await window.__TAURI__.dialog.open({ directory: true, defaultPath: S.output_dir, title: tr('Choose recordings folder') });
    else dir = await invoke('plugin:dialog|open', { options: { directory: true, defaultPath: S.output_dir } });
  } catch (e) { toast(trError(e), 'err'); }
  if (dir) { await save({ output_dir: dir }); renderSettings(); toast(tr('Recordings will be saved to {dir}', { dir: I18N.ltr(dir) })); }
};

async function renderPermissions() {
  const p = await invoke('get_permissions');
  $('#permBanner').classList.toggle('hidden', !!p.screen);
  const rows = [
    ['screen', 'Screen & System Audio Recording', 'Required to capture your screen', p.screen ? 'granted' : 'denied'],
    ['microphone', 'Microphone', 'To record your voice', p.microphone],
    ['camera', 'Camera', 'For the camera bubble', p.camera],
  ];
  const label = { granted: ['ok', 'Allowed'], denied: ['bad', 'Not allowed'], restricted: ['bad', 'Restricted'], prompt: ['warn', 'Not requested'] };
  $('#permList').innerHTML = rows.map(([k, title, desc, st]) => {
    const [cls, txt] = label[st] || label.prompt;
    const btn = st === 'granted' ? '' : st === 'prompt'
      ? `<button class="btn sm" data-req="${k}">${tr('Allow')}</button>`
      : `<button class="btn sm" data-open="${k}">${tr('Open Settings')}</button>`;
    return `<div class="row"><div class="label"><div class="t">${tr(title)}</div><div class="d">${tr(desc)}</div></div>
      <span class="status ${cls}"><i></i>${tr(txt)}</span>${btn}</div>`;
  }).join('');
  $$('[data-req]', $('#permList')).forEach((b) => (b.onclick = async () => {
    await invoke('request_permission', { kind: b.dataset.req });
    renderPermissions();
    if (b.dataset.req !== 'screen') { devices = await invoke('list_devices'); renderMics(); renderCameraOptions(); }
  }));
  $$('[data-open]', $('#permList')).forEach((b) => (b.onclick = () => invoke('open_privacy_settings', { kind: b.dataset.open })));
  return p;
}
$('#permGrant').onclick = async () => {
  const ok = await invoke('request_permission', { kind: 'screen' });
  if (!ok) invoke('open_privacy_settings', { kind: 'screen' });
};
$('#permRelaunch').onclick = () => invoke('relaunch');
$('#openLogs').onclick = () => invoke('open_log_folder');
$('#openAck').onclick = () => invoke('open_acknowledgements').catch(showError);

// ------------------------------------------------------------------ updates
const DAY = 864e5;
let updInfo = { enabled: false, version: '' };
let updFound = null;
let updView = '';
let updError = '';
let updProgress = null;
let updRequest = 0;
const updInfoReady = invoke('update_info').then((info) => {
  updInfo = info;
  try {
    const saved = JSON.parse(localStorage.updateFound || 'null');
    if (saved && saved.from === info.version) updFound = saved;
  } catch {}
}).catch(() => {});

function checkedWhen(ms) {
  const d = new Date(ms);
  const day = (t) => new Date(t).toDateString();
  const time = d.toLocaleTimeString(I18N.locale, { hour: 'numeric', minute: '2-digit' });
  if (day(d) === day(Date.now())) return tr('Last checked today at {time}', { time });
  if (day(d) === day(Date.now() - DAY)) return tr('Last checked yesterday at {time}', { time });
  return tr('Last checked on {date}', { date: d.toLocaleDateString(I18N.locale, { day: 'numeric', month: 'long', year: 'numeric' }) });
}

/** Release notes are Markdown from GitHub; shown as plain text. */
function plainNotes(md) {
  return String(md || '')
    .replace(/\r/g, '')
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/^#{1,6}\s+/gm, '')
    .replace(/^(\s*)[*-]\s+/gm, '$1• ')
    .replace(/\*\*(.+?)\*\*/g, '$1')
    .replace(/`([^`\n]+)`/g, '$1')
    .replace(/\[([^\]\n]+)\]\([^)\s]+\)/g, '$1')
    .trim();
}

function paintUpdates() {
  $('#updRow').classList.toggle('hidden', !updInfo.enabled);
  $('#updDot').classList.toggle('hidden', !updFound);
  const current = tr('Version {v}', { v: I18N.ltr(updInfo.version) });
  const last = Number(localStorage.lastUpdateCheck || 0);
  $('#updText').textContent = [
    current,
    updFound && tr('Version {v} is available', { v: I18N.ltr(updFound.version) }),
    last ? checkedWhen(last) : tr('Not checked yet'),
  ].filter(Boolean).join(' · ');

  if (!updView) return;
  const running = updView === 'downloading' || updView === 'installing';
  const named = I18N.ltr('Cuecast' + (updFound ? ' ' + updFound.version : ''));
  $('#updTitle').textContent = {
    checking: () => tr('Checking for updates…'),
    current: () => tr('You’re up to date'),
    // "Cuecast 1.0.1" as one left-to-right piece, so Arabic keeps it in order.
    available: () => tr('{app} is available', { app: named }),
    downloading: () => tr('Updating to {app}', { app: named }),
    installing: () => tr('Updating to {app}', { app: named }),
    failed: () => tr('Couldn’t check for updates'),
    notInstalled: () => tr('Cuecast wasn’t updated'),
  }[updView]();
  $('#updSub').textContent = updView === 'available' || running ? tr('You have version {v}.', { v: I18N.ltr(updInfo.version) }) : current;
  const notes = updView === 'available' && updFound ? plainNotes(updFound.notes) : '';
  $('#updNotes').textContent = notes;
  $('#updNotes').classList.toggle('hidden', !notes);

  const known = updProgress && updProgress.total > 0;
  const pct = known ? Math.min(100, Math.floor((updProgress.done / updProgress.total) * 100)) : 0;
  const waiting = updView === 'checking' || updView === 'installing' || (running && !known);
  $('#updRun').classList.toggle('hidden', !running && updView !== 'checking');
  $('#updProgress').classList.toggle('wait', waiting);
  $('#updBar').style.width = waiting ? '' : pct + '%';
  if (waiting) $('#updProgress').removeAttribute('aria-valuenow');
  else $('#updProgress').setAttribute('aria-valuenow', pct);
  $('#updStatus').textContent = updView === 'downloading' ? tr('Downloading…') : updView === 'installing' ? tr('Installing… Cuecast will reopen by itself.') : '';
  $('#updPct').textContent = updView !== 'downloading' || !updProgress ? '' : known ? I18N.ltr(pct + '%') : I18N.ltr((updProgress.done / 1e6).toFixed(0) + ' MB');

  $('#updError').textContent = updError ? tr(updError) : '';
  const next = { available: 'Install and Relaunch', failed: 'Try Again', notInstalled: 'Try Again' }[updView];
  $('#updGo').textContent = next ? tr(next) : '';
  $('#updGo').classList.toggle('hidden', !next);
  $('#updClose').textContent = tr({ available: 'Later', checking: 'Cancel', downloading: 'Cancel', current: 'OK' }[updView] || 'Close');
  $('#updClose').classList.toggle('hidden', updView === 'installing');
}

let updOpener = null;
function showUpdates(view, error = '') {
  if (!$('#updOverlay').classList.contains('show')) updOpener = document.activeElement;
  updView = view;
  updError = error;
  paintUpdates();
  $('#updOverlay').classList.add('show');
  const button = $('#updGo').classList.contains('hidden') ? $('#updClose') : $('#updGo');
  setTimeout(() => button.focus(), 50);
}

// One check at a time: the quiet one at launch and one asked for meanwhile share
// it, so an older answer can never land after a newer one.
let updPending = null;
function fetchUpdate() {
  if (updPending) return updPending;
  updPending = (async () => {
    localStorage.lastUpdateTry = Date.now();
    const found = await invoke('check_update');
    localStorage.lastUpdateCheck = Date.now();
    updFound = found;
    if (found) localStorage.updateFound = JSON.stringify({ ...found, from: updInfo.version });
    else localStorage.removeItem('updateFound');
  })().finally(() => { updPending = null; });
  return updPending;
}

async function checkUpdates() {
  await updInfoReady;
  if (!updInfo.enabled) return;
  if (['checking', 'downloading', 'installing'].includes(updView)) return;
  const request = ++updRequest;
  showUpdates('checking');
  let view;
  let error = '';
  try {
    await fetchUpdate();
    view = updFound ? 'available' : 'current';
  } catch (e) {
    view = 'failed';
    error = String(e);
  }
  if (request === updRequest) showUpdates(view, error);
  else paintUpdates();
}

async function checkUpdatesQuietly() {
  await updInfoReady;
  paintUpdates();
  if (!updInfo.enabled || updView || Date.now() - Number(localStorage.lastUpdateTry || 0) < DAY) return;
  await fetchUpdate().catch(() => {});
  paintUpdates();
}

async function installUpdate() {
  updProgress = null;
  showUpdates('downloading');
  try {
    // Exactly the version shown; if another turned up since, the app says so.
    await invoke('install_update', { version: updFound ? updFound.version : null });
  } catch (e) {
    if (String(e) === 'cancelled') hideUpdates();
    else showUpdates('notInstalled', trError(e));
  }
}

function hideUpdates() {
  updRequest++;
  updView = '';
  $('#updOverlay').classList.remove('show');
  if (updOpener && document.contains(updOpener)) updOpener.focus();
  updOpener = null;
}
function closeUpdates() {
  if (updView === 'installing') return;
  if (updView === 'downloading') invoke('cancel_update');
  else hideUpdates();
}

$('#updCheck').onclick = checkUpdates;
$('#updClose').onclick = closeUpdates;
$('#updGo').onclick = () => (updView === 'available' ? installUpdate() : checkUpdates());
document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape' || !updView) return;
  e.stopImmediatePropagation();
  if (updView !== 'downloading') closeUpdates();
}, true);
listen('update-progress', (e) => {
  if (updView !== 'downloading') return;
  if (e.payload.installing) showUpdates('installing');
  else { updProgress = e.payload; paintUpdates(); }
});

// Tab stays inside the dialog on top, so keys can't reach the page behind it.
document.addEventListener('keydown', (e) => {
  if (e.key !== 'Tab') return;
  const open = $$('.overlay.show');
  const top = open[open.length - 1];
  if (!top) return;
  const items = $$('button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])', top)
    .filter((el) => !el.disabled && el.offsetParent !== null);
  const first = items[0], last = items[items.length - 1];
  if (!items.length) e.preventDefault();
  else if (!top.contains(document.activeElement)) { e.preventDefault(); (e.shiftKey ? last : first).focus(); }
  else if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
  else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
});

// ------------------------------------------------------------------ recording lifecycle
async function showDone(path) {
  $('#donePath').textContent = I18N.ltr(path);
  $('#doneThumb').style.backgroundImage = '';
  $('#doneOverlay').classList.add('show');
  setTimeout(() => $('#doneExport').focus(), 50);
  $('#doneOpen').onclick = () => invoke('open_file', { path }).catch(fileGone);
  $('#doneExport').onclick = () => { $('#doneOverlay').classList.remove('show'); openExport(path); };
  $('#doneReveal').onclick = () => invoke('reveal_file', { path }).catch(fileGone);
  const meta = await invoke('recording_meta', { path });
  if (meta.thumbnail) $('#doneThumb').style.backgroundImage = `url(${meta.thumbnail})`;
  const proj = (path.match(/([^/]+)\.cuecast\//) || [])[1];
  if (meta.duration) $('#donePath').textContent = I18N.ltr(`${fmtTime(meta.duration)} · ${Math.round(meta.width)}×${Math.round(meta.height)}`) + ` · ${proj || path.split('/').pop()}`;
}
$('#doneClose').onclick = () => $('#doneOverlay').classList.remove('show');
document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape') return;
  $('#doneOverlay').classList.remove('show');
  if (!exp.running) closeExport();
});

// ------------------------------------------------------------------ export
const EXPORT_DESC = {
  original: 'Exactly as recorded',
  high: 'Sharp text · YouTube, LMS, Drive',
  medium: 'Smaller · good for sharing',
  low: 'Smallest · email and chat',
};
let exp = { plan: null, path: '', id: 0, running: false, out: '' };

function closeExport() { $('#exportOverlay').classList.remove('show'); }
function exportView(which) {
  $('#exForm').classList.toggle('hidden', which !== 'form');
  $('#exYt').classList.toggle('hidden', which !== 'yt');
  $('#exRun').classList.toggle('hidden', which !== 'run');
  $('#exDone').classList.toggle('hidden', which !== 'done');
}

async function openExport(path) {
  // One export at a time in this window: replacing it would lose the running one.
  if (exp.running) { $('#exportOverlay')?.classList.add('show'); toast(tr('Wait for the current export to finish.')); return; }
  let plan;
  try { plan = await invoke('export_plan', { path }); } catch (e) { showError(String(e)); return; }
  exp = { plan, path, id: 0, running: false, out: '' };
  const preset = plan.presets.some((p) => p.key === S.export_preset) ? S.export_preset : 'high';
  const codec = S.export_codec === 'hevc' ? 'hevc' : 'h264';
  exp.preset = preset; exp.codec = codec;
  exp.mic = Math.round((plan.mic_volume ?? 1) * 100);
  exp.sys = Math.round((plan.system_volume ?? 1) * 100);
  $('#exTitle').textContent = plan.title;
  $('#exSub').textContent = I18N.ltr(`${fmtTime(plan.duration)} · ${Math.round(plan.width)}×${Math.round(plan.height)}`) + (plan.is_project ? ' · ' + tr('Project') : '');
  $('#exThumb').style.backgroundImage = plan.thumbnail ? `url(${plan.thumbnail})` : '';
  renderExportPresets();
  bindSeg($('#exCodec'), codec, (v) => { exp.codec = v; renderExportPresets(); });
  const pct = (v) => (v === 0 ? tr('Muted') : numFmt(0).format(v) + '%');
  $('#exVolumes').classList.toggle('hidden', !(plan.has_mic || plan.has_system));
  $('#exMicWrap').classList.toggle('hidden', !plan.has_mic);
  $('#exSysWrap').classList.toggle('hidden', !plan.has_system);
  const vol = (id, key) => {
    const el = bindRange(id, exp[key], pct, (v) => { exp[key] = v; });
    el.oninput = () => { exp[key] = Number(el.value); $('#' + id + 'Val').textContent = pct(exp[key]); };
    el.ondblclick = () => { el._cancelSave?.(); exp[key] = 100; el.value = 100; paintRange(el); $('#' + id + 'Val').textContent = pct(100); };
  };
  vol('exMic', 'mic');
  vol('exSys', 'sys');
  exportView('form');
  $('#exportOverlay').classList.add('show');
  setTimeout(() => $('#exGo').focus(), 50);
}

function renderExportPresets() {
  const plan = exp.plan;
  $('#exPresets').innerHTML = plan.presets.map((p) => {
    const bytes = exp.codec === 'hevc' ? p.bytes_hevc : p.bytes_h264;
    const res = I18N.ltr(`${Math.round(p.width)}×${Math.round(p.height)}`);
    return `<button class="preset${p.key === exp.preset ? ' on' : ''}" role="radio" aria-checked="${p.key === exp.preset}" data-k="${p.key}">
      <div class="t">${esc(tr(p.label))}</div><span class="size">${p.key === 'original' ? fmtSize(bytes) : tr('up to {size}', { size: fmtSize(bytes) })}</span>
      <div class="d">${res} · ${EXPORT_DESC[p.key] ? tr(EXPORT_DESC[p.key]) : ''}</div></button>`;
  }).join('');
  $$('#exPresets .preset').forEach((b) => (b.onclick = () => { exp.preset = b.dataset.k; renderExportPresets(); }));
  const original = exp.preset === 'original';
  $('#exCodecRow').classList.toggle('disabled', original);
  $$('#exCodec button').forEach((b) => (b.disabled = original));
  $('#exCodecHint').textContent = tr(original ? 'Kept as recorded'
    : exp.codec === 'hevc' ? 'HEVC — about 40% smaller; plays on recent devices'
    : 'H.264 — plays everywhere');
}

$('#exCancel').onclick = closeExport;
$('#exClose').onclick = closeExport;
$('#exGo').onclick = async () => {
  const plan = exp.plan;
  const label = plan.presets.find((p) => p.key === exp.preset)?.label || '';
  // "Original" keeps the kind of file it was recorded as.
  const mov = exp.preset === 'original' && plan.format === 'mov';
  const kinds = [{ name: tr('MPEG-4 video'), extensions: ['mp4'] }, { name: tr('QuickTime movie'), extensions: ['mov'] }];
  const name = `${plan.title} – ${label}.${mov ? 'mov' : 'mp4'}`.replace(/[/:]/g, '-');
  let dest = null;
  try {
    dest = await window.__TAURI__.dialog.save({
      title: tr('Export video'), defaultPath: plan.default_dir + '/' + name,
      filters: mov ? kinds.reverse() : kinds,
    });
  } catch (e) { showError(String(e)); return; }
  if (!dest) return;
  if (!/\.(mp4|mov)$/i.test(dest)) dest += mov ? '.mov' : '.mp4';
  save({ export_preset: exp.preset, export_codec: exp.codec });
  $('#exBar').style.width = '0%'; $('#exPct').textContent = ''; $('#exStatus').textContent = tr('Exporting…');
  exportView('run');
  exp.running = true; exp.out = dest; exp.id = 0;
  try {
    const id = await invoke('export_recording', { args: {
      path: exp.path, preset: exp.preset, hevc: exp.codec === 'hevc',
      mic_volume: plan.has_mic ? exp.mic / 100 : null,
      system_volume: plan.has_system ? exp.sys / 100 : null,
      dest,
    } });
    exp.id = id;
    // A quick copy can finish before its id arrives here: handle what came early.
    const early = earlyExport.get(id);
    earlyExport.clear();
    if (early?.done) onExportDone(early.done);
    else if (early?.progress) onExportProgress(early.progress);
  } catch (e) { exp.running = false; exportView('form'); showError(String(e)); }
};
const earlyExport = new Map();
function stashEarly(kind, p) {
  if (!exp.running || exp.id) return false;
  const e = earlyExport.get(p.id) || {};
  e[kind] = p;
  earlyExport.set(p.id, e);
  return true;
}
$('#exStop').onclick = () => { if (exp.id) invoke('cancel_export', { id: exp.id }); $('#exStatus').textContent = tr('Cancelling…'); };
listen('export-progress', (e) => {
  const p = e.payload || {};
  if (stashEarly('progress', p)) return;
  onExportProgress(p);
});
function onExportProgress(p) {
  if (p.id !== exp.id) return;
  const pc = Math.round((p.progress || 0) * 100);
  $('#exBar').style.width = pc + '%';
  $('#exPct').textContent = pc + '%';
}
listen('export-done', (e) => {
  const p = e.payload || {};
  if (stashEarly('done', p)) return;
  onExportDone(p);
});
function onExportDone(p) {
  if (p.id !== exp.id) return;
  exp.running = false;
  if (p.cancelled) { exportView('form'); toast(tr('Export cancelled')); return; }
  if (p.error) { exportView('form'); showError(p.error, tr('Export failed: ')); return; }
  $('#exBar').style.width = '100%';
  const file = p.path.split('/').pop();
  $('#exDoneMsg').textContent = tr('Exported “{file}”.', { file });
  $('#exOpen').onclick = () => invoke('open_export', { path: p.path, reveal: false }).catch(fileGone);
  $('#exReveal').onclick = () => invoke('open_export', { path: p.path, reveal: true }).catch(fileGone);
  exportView('done');
  setTimeout(() => $('#exReveal').focus(), 50);
}

listen('recording-state', (e) => {
  const p = e.payload || {};
  state = p.state === 'idle' ? 'idle' : p.state;
  syncLive();
  if (p.state === 'recording') reachedRecording = true;
  // The waveform stops while recording (the recording bar shows live levels) and comes back after.
  if (p.state !== 'idle') { stopMeter(); stopListening(); } else setTimeout(() => startMeter(false), 300);
  $('#procOverlay').classList.toggle('show', p.state === 'processing');
  if (p.state === 'idle') {
    if (p.error) showError(p.error, reachedRecording && !p.finished ? tr('Recording stopped: ') : '');
    if (p.warning) showError(p.warning);
    if (p.finished) { if (!courseFinish(p.path)) showDone(p.path); }
    else if (p.discarded) toast(tr('Recording discarded'));
    else if (p.cancelled) toast(tr('Recording cancelled'));
    reachedRecording = false;
    loadLibrary();
    refreshDevices(); // what was plugged in or out while recording
  }
});
listen('settings-not-saved', () => showError(tr('Your settings couldn’t be saved. Check that your disk isn’t full.')));
listen('shortcut-start', () => startRecording());
// Claude (through Settings → Claude) asks to start, change settings or show a page.
listen('mcp-start', async (e) => {
  let error = null;
  try { error = (await startRecording()) || null; } catch (err) { error = String(err); }
  invoke('mcp_started', { id: e.payload, error });
});
// Re-reads the settings and redraws everything that shows them (after an AI app
// or a profile changed several at once).
async function refreshFromSettings() {
  S = await invoke('get_settings');
  renderRecordPanel(); renderQuality(); renderPrompterControls(); paintCamEnabled();
  renderMics(); renderCameraOptions(); renderSummary();
  // A profile may pick another screen: move the highlight (no redraw, so thumbnails stay).
  $$('#displayList .source').forEach((b) => b.classList.toggle('active', Number(b.dataset.id) === S.display_id));
  if ($('#page-settings').classList.contains('active')) renderSettings();
}
listen('mcp-refresh', async () => {
  await refreshFromSettings();
  loadLibrary(); // the recordings folder may have changed
});
// The recorder bar changed settings, or something went wrong there.
listen('bar-changed', refreshFromSettings);
listen('bar-error', async (e) => { await surface(); showError(e.payload); });
listen('mcp-go', async (e) => { go(e.payload); });
listen('area-selected', async (e) => {
  if (!e.payload) return;
  await save({ area: e.payload, display_id: e.payload.display_id, mode: 'area' });
  setMode('area', false);
  renderArea();
});
listen('prompter-visibility', (e) => { prompterOpen = !!e.payload; if (!prompterOpen) prompterPlaying = false; paintPrompterButtons(); });
listen('prompter-status', (e) => { prompterPlaying = !!(e.payload && e.payload.playing); paintPrompterButtons(); });
listen('settings-changed', (e) => {
  const patch = e.payload.patch || {};
  S = e.payload.settings;
  if ('camera_enabled' in patch) paintCamEnabled();
  if ('show_in_menu_bar' in patch || 'show_in_dock' in patch) renderPresence();
  if ('camera_shape' in patch || 'camera_size' in patch || 'camera_mirror' in patch) renderRecordPanel();
  if (patch.prompter) renderPrompterControls();
  renderSummary();
  // An AI app or a profile opens the bubble right after this: include the new window.
  if ('camera_enabled' in patch) setTimeout(() => syncLive(true), 700);
  else renderStage();
});

// ------------------------------------------------------------------ keyboard shortcuts
const SC_SYMBOLS = { Ctrl: '⌃', Alt: '⌥', Shift: '⇧', Cmd: '⌘' };
let shortcutList = [];
let scListening = null; // { action, button }

/** "⌘⇧9" → <kbd>⌘</kbd> <kbd>⇧</kbd> <kbd>9</kbd> */
function keysHtml(label) {
  if (!label) return `<span class="off">${tr('Off|shortcut')}</span>`;
  const parts = [];
  let rest = label;
  while (rest && '⌃⌥⇧⌘'.includes(rest[0])) { parts.push(rest[0]); rest = rest.slice(1); }
  if (rest) parts.push(rest);
  const html = parts.map((p) => `<kbd>${escapeHtml(p)}</kbd>`).join(' ');
  return I18N.lang === 'ar' ? `<bdi dir="ltr">${html}</bdi>` : html;
}
function escapeHtml(t) { return String(t).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])); }

function renderShortcuts(list) {
  if (list) shortcutList = list;
  for (const sc of shortcutList) {
    const row = $(`.sc-row[data-action="${sc.action}"]`);
    if (row) {
      row.classList.toggle('custom', !sc.is_default);
      const btn = $('.sc-key', row);
      if (!(scListening && scListening.button === btn)) btn.innerHTML = keysHtml(sc.label);
      $('.sc-reset', row).title = tr('Restore default ({keys})', { keys: I18N.ltr(sc.default_label) });
    }
    const hint = $(`[data-sc-hint="${sc.action}"]`);
    if (hint) {
      $('.keys', hint).innerHTML = keysHtml(sc.label);
      hint.classList.toggle('off', !sc.label);
    }
    if (sc.action === 'record') {
      const kb = $('#recordKb');
      kb.textContent = I18N.ltr(sc.label);
      kb.classList.toggle('hidden', !sc.label);
    }
  }
}

function scMessage(text, ok = false) {
  const m = $('#scMsg');
  m.textContent = text || '';
  m.classList.toggle('ok', ok);
  m.classList.toggle('hidden', !text);
}

function stopListening(restore = true) {
  if (!scListening) return;
  const { button } = scListening;
  scListening = null;
  button.classList.remove('listening');
  invoke('suspend_shortcuts', { on: false });
  if (restore) renderShortcuts();
}

function startListening(action, button) {
  if (state !== 'idle') { scMessage(tr('Shortcuts can be changed when you’re not recording.')); return; }
  stopListening();
  scListening = { action, button };
  button.classList.add('listening');
  button.innerHTML = `${tr('Type shortcut')}<span class="hint">${tr('esc cancels · ⌫ turns off')}</span>`;
  scMessage('');
  // Release the current shortcuts so pressing them is captured here instead.
  invoke('suspend_shortcuts', { on: true });
}

async function applyShortcut(action, accel) {
  try {
    const list = await invoke('set_shortcut', { action, accel });
    stopListening(false);
    renderShortcuts(list);
    const sc = list.find((x) => x.action === action);
    scMessage(sc.label ? tr('Saved: {keys}', { keys: I18N.ltr(sc.label) }) : tr('Shortcut turned off.'), true);
  } catch (err) {
    // Stay in listening mode so another combination can be tried.
    scMessage(trError(err));
    if (scListening && scListening.action === action) scListening.button.innerHTML = `${tr('Try another')}<span class="hint">${tr('esc cancels')}</span>`;
  }
}

const MODIFIER_CODES = new Set(['MetaLeft', 'MetaRight', 'ShiftLeft', 'ShiftRight', 'AltLeft', 'AltRight', 'ControlLeft', 'ControlRight', 'CapsLock', 'Fn', 'FnLock', 'OSLeft', 'OSRight']);

// Capture phase: while listening, every key goes to the recorder only.
window.addEventListener('keydown', (e) => {
  if (!scListening) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  const mods = ['Ctrl', 'Alt', 'Shift', 'Cmd'].filter((m) => ({ Ctrl: e.ctrlKey, Alt: e.altKey, Shift: e.shiftKey, Cmd: e.metaKey })[m]);
  if (MODIFIER_CODES.has(e.code)) {
    // Show the modifiers held so far.
    scListening.button.innerHTML = mods.length ? keysHtml(mods.map((m) => SC_SYMBOLS[m]).join('')) + ' <span class="hint">…</span>' : `${tr('Type shortcut')}<span class="hint">${tr('esc cancels · ⌫ turns off')}</span>`;
    return;
  }
  if (!mods.length && e.code === 'Escape') { stopListening(); scMessage(''); return; }
  if (!mods.length && (e.code === 'Backspace' || e.code === 'Delete')) { applyShortcut(scListening.action, ''); return; }
  applyShortcut(scListening.action, [...mods, e.code].join('+'));
}, true);
window.addEventListener('keyup', (e) => { if (scListening) { e.preventDefault(); e.stopImmediatePropagation(); } }, true);
window.addEventListener('blur', () => stopListening());

for (const row of $$('.sc-row')) {
  const action = row.dataset.action;
  $('.sc-key', row).addEventListener('click', (e) => {
    const btn = e.currentTarget;
    if (scListening && scListening.button === btn) { stopListening(); return; }
    startListening(action, btn);
  });
  $('.sc-reset', row).addEventListener('click', () => { stopListening(); applyShortcut(action, null); });
}
document.addEventListener('click', (e) => {
  if (scListening && !e.target.closest('.sc-ctl')) stopListening();
});
listen('shortcuts-changed', (e) => renderShortcuts(e.payload));

// ------------------------------------------------------------------ language
let booted = false;
let langDirty = false;
function repaintLanguage() {
  const page = $('.nav-item.active')?.dataset.page || 'record';
  $('#pageTitle').textContent = PAGE_TITLES[page] ? tr(PAGE_TITLES[page]) : 'Cuecast';
  if (page === 'settings') renderSettings();
  renderRecordPanel();
  renderPrompterControls();
  renderQuality();
  renderDisplays();
  renderWindows();
  renderArea();
  renderMics(false);
  renderCameraOptions(false);
  renderVolumes();
  renderSummary();
  renderShortcuts();
  paintPrompterButtons();
  updateWordStats();
  if (!scListening) scMessage('');
  if (meter.id) $('#micTest').textContent = tr('Stop');
  else startMeter(false);
  if (exp.plan && $('#exportOverlay').classList.contains('show')) renderExportPresets();
  paintUpdates();
  loadLibrary();
}
I18N.onChange(() => {
  if (booted) repaintLanguage();
  else langDirty = true;
});

// ------------------------------------------------------------------ boot
(async function boot() {
  hydrateIcons();
  await I18N.ready;
  langDirty = false;
  S = await invoke('get_settings');
  invoke('get_shortcuts').then(renderShortcuts);
  renderRecordPanel();
  renderQuality();
  renderPrompterControls();
  paintPrompterButtons();
  const perms = await renderPermissions();
  devices = await invoke('list_devices');
  renderMics();
  renderCameraOptions();
  if (perms.screen) await loadSources();
  else { renderDisplays(); renderSummary(); }
  loadLibrary();
  booted = true;
  if (langDirty) repaintLanguage();
  const openProject = (m) => {
    if (!m) return;
    invoke('take_pending_open'); // handled now
    if (m.error) { showError(m.error); return; }
    go('library');
    if (state === 'idle') openExport(m.path);
  };
  listen('open-project', (e) => openProject(e.payload));
  invoke('mcp_ready').catch(() => {});
  invoke('take_pending_open').then(openProject);
  const menuAction = async () => {
    const action = await invoke('take_menu_action');
    if (action === 'settings') go('settings');
    if (action === 'update') checkUpdates();
  };
  listen('menu-action', menuAction);
  menuAction();
  invoke('debug_ui').then(async (d) => {
    if (!d) return;
    if (d.noanim) { const st = document.createElement('style'); st.textContent = '*,*::before,*::after{animation:none!important;transition:none!important}'; document.head.appendChild(st); }
    if (d.page) go(d.page);
    if (d.focus) setTimeout(() => $(d.focus)?.scrollIntoView({ block: 'center' }), 300);
    if (d.click) d.click.split('|').forEach((c, i) => setTimeout(() => {
      const [sel, value] = c.split(':=');
      if (value !== undefined) $(sel).value = value; else if (sel[0] === '!') invoke(sel.slice(1)); else if (sel !== 'wait') $(sel)?.click();
    }, 2500 + i * 1500));
    if (d.click) setTimeout(() => { if (d.key) window.dispatchEvent(new KeyboardEvent('keydown', JSON.parse(d.key))); }, 2500);
    if (d.export) { const f = (await invoke('list_recordings'))[0]; if (f) openExport(f.path); }
  }).catch(() => {});
  const firstShown = () => {
    if (mainShown) return;
    mainShown = true;
    pumpThumbs();
    startMeter(false);
    checkUpdatesQuietly();
    setTimeout(async () => {
      for (const n of await invoke('take_notices').catch(() => [])) toast(trError(n), 'err', 9000);
      loadLibrary();
    }, 1500);
    if (S.camera_enabled) invoke('open_camera').catch(() => {}).then(() => syncLive(true));
    else syncLive();
  };
  await listen('main-shown', firstShown);
  if (await invoke('main_window_shown').catch(() => true)) firstShown();
  window.addEventListener('focus', async () => {
    const p = await invoke('get_permissions');
    $('#permBanner').classList.toggle('hidden', !!p.screen);
    if (p.screen && !sources.displays.length) loadSources();
  });
})();
