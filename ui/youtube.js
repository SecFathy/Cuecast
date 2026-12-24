// YouTube: the "YouTube…" step of the export window, and the list of uploads in
// the Library. The work itself happens in youtube.rs.
let yt = { configured: false, channels: [], videos: [] };
let ytAdding = false;       // waiting for the browser
const ytProgress = new Map();
const ytDrafts = new Map(); // title and description typed so far, by recording

async function loadYoutube() { applyYoutube(await invoke('youtube_state')); }
function applyYoutube(s) {
  yt = s;
  renderUploads();
  paintChannels();
}
listen('youtube-changed', (e) => applyYoutube(e.payload));
listen('youtube-progress', (e) => {
  const { id, progress } = e.payload;
  ytProgress.set(id, progress);
  const row = $(`#ytUploads .lesson[data-id="${id}"]`);
  const bar = row && $('.ex-progress > div', row);
  if (!bar) return;
  const pc = Math.round(progress * 100) + '%';
  bar.style.width = pc;
  $('.pct', row).textContent = pc;
});
const YT_PRIVACY = { private: 'Private', unlisted: 'Unlisted', public: 'Public' };
const ytPrivacy = (p) => (YT_PRIVACY[p] ? tr(YT_PRIVACY[p]) : '');
listen('youtube-uploaded', (e) => {
  const { title, asked, privacy } = e.payload;
  const p = ytPrivacy(privacy).toLowerCase();
  if (asked !== privacy) showError(tr('“{title}” is on YouTube, but YouTube made it {privacy}. Change it in YouTube Studio.', { title, privacy: p }));
  else toast(tr('“{title}” is on YouTube ({privacy})', { title, privacy: p }));
});

// ------------------------------------------------------------------ uploads, in the Library
const YT_STATUS = { exporting: 'Exporting…', waiting: 'Waiting to upload…', uploading: 'Uploading…' };
function renderUploads() {
  $('#ytUploads').classList.toggle('hidden', !yt.videos.length);
  const btn = (act, ic, label, text = '') => `<button class="btn sm ghost" data-act="${act}" ${text ? '' : `aria-label="${label}"`} title="${label}">${icon(ic)}${text}</button>`;
  $('#ytRows').innerHTML = yt.videos.map((v) => {
    const busy = v.status in YT_STATUS;
    const moving = busy && v.status !== 'waiting';
    if (!moving) ytProgress.delete(v.id);
    const pc = Math.round((ytProgress.get(v.id) || 0) * 100) + '%';
    const where = v.channel ? ` · ${esc(v.channel)}` : '';
    const sub = v.status === 'failed' ? `<span class="bad">${esc(trError(v.error))}</span>`
      : v.status === 'done' ? `${esc(tr('On YouTube · {privacy}', { privacy: ytPrivacy(v.privacy) }))}${where}`
      : `${tr(YT_STATUS[v.status])}${moving ? ` <span class="pct">${pc}</span>` : ''}${where}`;
    return `<div class="lesson" data-id="${v.id}">
      <span class="num ${v.status}">${icon(v.status === 'done' ? 'check' : v.status === 'failed' ? 'alert' : 'youtube')}</span>
      <div class="label"><div class="t" dir="auto">${esc(v.title)}</div><div class="d">${sub}</div>${moving ? `<div class="ex-progress"><div style="width:${pc}"></div></div>` : ''}</div>
      ${v.status === 'done' ? btn('open', 'external', tr('Watch on YouTube'), tr('Watch')) + btn('edit', 'edit', tr('Edit in YouTube Studio')) : ''}
      ${v.status === 'failed' ? btn('retry', 'refresh', tr('Try again'), tr('Retry')) : ''}
      ${busy ? btn('cancel', 'close', tr('Cancel'), tr('Cancel')) : btn('dismiss', 'x', tr('Remove from this list'))}
    </div>`;
  }).join('');
  $$('#ytRows [data-act]').forEach((b) => (b.onclick = async () => {
    const id = b.closest('.lesson').dataset.id;
    const act = b.dataset.act;
    try {
      if (act === 'open' || act === 'edit') await invoke('youtube_open', { id, edit: act === 'edit' });
      else await invoke('youtube_' + act, { id });
    } catch (e) { showError(String(e)); }
  }));
}

// ------------------------------------------------------------------ details, in the export window
function paintChannels(prefer) {
  const sel = $('#ytChannel');
  const want = prefer || sel.value || S.youtube_channel;
  const list = yt.channels;
  sel.innerHTML = list.length ? list.map((c) => `<option value="${esc(c.id)}">${esc(c.title)}${c.handle ? ` (${esc(c.handle)})` : ''}</option>`).join('') : `<option value="">${tr('No channel yet')}</option>`;
  if (list.some((c) => c.id === want)) sel.value = want;
  const c = list.find((x) => x.id === sel.value);
  sel.disabled = !list.length || ytAdding;
  $('#ytAdd').textContent = tr(ytAdding ? 'Cancel' : !list.length ? 'Sign in with Google' : c?.expired ? 'Sign in again' : 'Add channel…');
  $('#ytRemove').classList.toggle('hidden', !c || ytAdding);
  $('#ytHint').textContent = tr(ytAdding ? 'Continue in your browser. If you have several channels, Google asks which one to use.'
    : !yt.configured ? 'Google needs a one-time setup first.'
    : c?.expired ? 'The sign-in for this channel has expired.' : '');
  $('#ytGo').disabled = ytAdding || !c || c.expired;
}
$('#ytChannel').onchange = () => paintChannels();
$('#ytAdd').onclick = async () => {
  if (ytAdding) { invoke('course_pick_cancel'); return; }
  if (!yt.configured) { openGoogleSetup(); return; }
  ytAdding = true;
  $('#ytError').textContent = '';
  paintChannels();
  let id = null;
  try { id = await invoke('youtube_add_channel'); } catch (e) { if (String(e) !== 'cancelled') $('#ytError').textContent = trError(e); }
  ytAdding = false;
  await loadYoutube();
  if (id) { $('#ytChannel').value = id; paintChannels(); }
};
$('#ytRemove').onclick = async () => {
  const c = yt.channels.find((x) => x.id === $('#ytChannel').value);
  if (!c || !(await courseAsk(tr('Remove “{title}” from Cuecast? Uploads to it stop. Videos already on YouTube stay there.', { title: c.title }), tr('Remove')))) return;
  try { await invoke('youtube_remove_channel', { id: c.id }); } catch (e) { showError(String(e)); }
};

// YouTube counts title characters (not the pairs JavaScript uses for emoji),
// and description bytes, where Arabic letters take two and emoji four.
const ytLength = (s) => [...s.trim()].length;
const ytBytes = (s) => new TextEncoder().encode(s.trim()).length;
function paintCounts() {
  for (const [id, max, count] of [['ytTitle', 100, ytLength], ['ytDesc', 5000, ytBytes]]) {
    const n = count($('#' + id).value);
    const el = $(`#${id}Count`);
    el.textContent = `${numFmt(0).format(n)} / ${numFmt(0).format(max)}`;
    el.classList.toggle('over', n > max);
  }
}
$('#ytTitle').oninput = $('#ytDesc').oninput = () => {
  ytDrafts.set(exp.path, { title: $('#ytTitle').value, desc: $('#ytDesc').value });
  $('#ytError').textContent = '';
  paintCounts();
};
$('#exYoutube').onclick = () => {
  const draft = ytDrafts.get(exp.path);
  $('#ytTitle').value = draft?.title ?? exp.plan.title;
  // A profile's YouTube part fills these in; otherwise Private, and ask about kids.
  $('#ytDesc').value = draft?.desc ?? (S.youtube_description || '');
  $('#ytPrivacy').value = ['private', 'unlisted', 'public'].includes(S.youtube_privacy) ? S.youtube_privacy : 'private';
  $('#ytKids').value = S.youtube_kids === true ? 'yes' : S.youtube_kids === false ? 'no' : '';
  $('#ytError').textContent = '';
  const label = exp.plan.presets.find((p) => p.key === exp.preset)?.label || '';
  $('#ytNote').textContent = tr('Quality: {label}. You can keep using Cuecast while it uploads; follow it in the Library.', { label: tr(label) });
  paintCounts();
  // The channel last used, or the one the applied profile set.
  paintChannels(S.youtube_channel);
  exportView('yt');
  setTimeout(() => $('#ytTitle').select(), 50);
};
$('#ytBack').onclick = () => exportView('form');
$('#ytGo').onclick = async () => {
  const kids = $('#ytKids').value;
  if (!kids) { $('#ytError').textContent = tr('YouTube requires you to say whether the video is made for kids.'); $('#ytKids').focus(); return; }
  const { plan, path } = exp;
  const channel = $('#ytChannel').value;
  $('#ytGo').disabled = true;
  try {
    await invoke('youtube_publish', { args: {
      path, preset: exp.preset, hevc: exp.codec === 'hevc',
      mic_volume: plan.has_mic ? exp.mic / 100 : null,
      system_volume: plan.has_system ? exp.sys / 100 : null,
      channel, title: $('#ytTitle').value, description: $('#ytDesc').value,
      privacy: $('#ytPrivacy').value, made_for_kids: kids === 'yes',
    } });
    ytDrafts.delete(path);
    save({ youtube_channel: channel, export_preset: exp.preset, export_codec: exp.codec });
    closeExport();
    go('library');
  } catch (e) { $('#ytError').textContent = trError(e); }
  paintChannels();
};

I18N.onChange(() => { renderUploads(); paintChannels(); });
loadYoutube().catch((e) => console.warn(e));
